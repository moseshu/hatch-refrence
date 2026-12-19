//! Asynchronous approval queue.
//!
//! Approvals are events, not blocking prompts: an action that needs consent is
//! written here and the workflow/agent carries on. The user decides later
//! (`hatch approvals approve <id>`), and an executor runs the *stored* payload —
//! exactly what the user saw. Editing means rejecting and creating a new
//! approval. Expired approvals never execute.

use crate::action::ActionClass;
use chrono::Duration;
use hatch_core::time::{parse_rfc3339, to_rfc3339, Timestamp};
use hatch_core::{ids, Error, Result};
use hatch_store::{params, rusqlite, Db, DbResultExt, OptionalExtension};
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Expired,
    Executed,
    Failed,
    /// M1 (§10.2): a plan version moved on, so this approval — requested
    /// under the old version — can no longer trigger any action. Like
    /// `Expired`, it is terminal and can never be decided or executed.
    Invalidated,
    /// P0 (approval unification): the action was attempted but its
    /// outcome is unknown — the supplier may have executed it and
    /// the receipt was lost. Terminal for execution (never decided
    /// or executed again) and distinct from `Failed`: a failure is
    /// a definite "did not happen", this is "cannot tell". The
    /// waiting task stays waiting until a human reconciles it
    /// against the supplier; nothing retries it automatically.
    NeedsReview,
}

impl ApprovalStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ApprovalStatus::Pending => "pending",
            ApprovalStatus::Approved => "approved",
            ApprovalStatus::Rejected => "rejected",
            ApprovalStatus::Expired => "expired",
            ApprovalStatus::Executed => "executed",
            ApprovalStatus::Failed => "failed",
            ApprovalStatus::Invalidated => "invalidated",
            ApprovalStatus::NeedsReview => "needs_review",
        }
    }

    pub fn parse(s: &str) -> Result<ApprovalStatus> {
        [
            ApprovalStatus::Pending,
            ApprovalStatus::Approved,
            ApprovalStatus::Rejected,
            ApprovalStatus::Expired,
            ApprovalStatus::Executed,
            ApprovalStatus::Failed,
            ApprovalStatus::Invalidated,
            ApprovalStatus::NeedsReview,
        ]
        .into_iter()
        .find(|x| x.as_str() == s)
        .ok_or_else(|| Error::Invalid(format!("unknown approval status {s}")))
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Approval {
    pub id: String,
    pub idempotency_key: String,
    /// Executor kind, e.g. `send_email`, `create_event`.
    pub kind: String,
    pub class: ActionClass,
    pub title: String,
    /// Human-readable rendering of exactly what will happen.
    pub preview: String,
    pub payload: Value,
    pub payload_hash: String,
    pub reasons: Vec<String>,
    pub status: ApprovalStatus,
    /// Who asked: `triage:<run>`, `chat:<session>`.
    pub origin: String,
    /// The turn that asked, when the approval is a question bound to
    /// one turn (`ask_user`). Empty for approvals recorded before
    /// this column existed and for approvals no turn owns: an empty
    /// turn id never matches a real turn, so an unbound answer can
    /// never be borrowed as another turn's clarification.
    pub turn_id: String,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    pub decided_at: Option<Timestamp>,
    pub note: String,
}

/// Note prefix of an approval a newer proposal replaced, followed by the
/// newer approval's id (see [`ApprovalQueue::supersede`]).
pub const SUPERSEDED_BY: &str = "已由新提议取代：";

impl Approval {
    /// The approval that replaced this one, when a newer proposal
    /// superseded it. Its action is free to be proposed again.
    pub fn superseded_by(&self) -> Option<&str> {
        if self.status != ApprovalStatus::Invalidated {
            return None;
        }
        self.note.strip_prefix(SUPERSEDED_BY)
    }

    /// The stored payload still matches the hash recorded at submission.
    pub fn payload_intact(&self) -> bool {
        hash_payload(&self.payload) == self.payload_hash
    }
}

#[derive(Clone, Debug)]
pub struct NewApproval {
    pub idempotency_key: String,
    pub kind: String,
    pub class: ActionClass,
    pub title: String,
    pub preview: String,
    pub payload: Value,
    pub reasons: Vec<String>,
    pub origin: String,
    /// The turn that asks, for approvals bound to one turn
    /// (`ask_user`). Empty when the caller has no turn (batch
    /// proposals, drills): the row is then unbound by design.
    pub turn_id: String,
    pub ttl: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Created(String),
    /// Same idempotency key already queued (re-run of a workflow).
    Existing(String, ApprovalStatus),
}

impl SubmitOutcome {
    pub fn id(&self) -> &str {
        match self {
            SubmitOutcome::Created(id) | SubmitOutcome::Existing(id, _) => id,
        }
    }
}

pub fn hash_payload(v: &Value) -> String {
    ids::digest(&[&v.to_string()])
}

const COLS: &str = "id, idempotency_key, kind, action_class, title, preview, payload, payload_hash, reasons, status, origin, created_at, expires_at, decided_at, note, turn_id";

fn row_to_approval(r: &rusqlite::Row) -> rusqlite::Result<Approval> {
    let class: String = r.get(3)?;
    let payload: String = r.get(6)?;
    let reasons: String = r.get(8)?;
    let status: String = r.get(9)?;
    let created: String = r.get(11)?;
    let expires: String = r.get(12)?;
    let decided: Option<String> = r.get(13)?;
    Ok(Approval {
        id: r.get(0)?,
        idempotency_key: r.get(1)?,
        kind: r.get(2)?,
        class: ActionClass::parse(&class).unwrap_or(ActionClass::Payment),
        title: r.get(4)?,
        preview: r.get(5)?,
        payload: serde_json::from_str(&payload).unwrap_or(Value::Null),
        payload_hash: r.get(7)?,
        reasons: serde_json::from_str(&reasons).unwrap_or_default(),
        status: ApprovalStatus::parse(&status).unwrap_or(ApprovalStatus::Failed),
        origin: r.get(10)?,
        turn_id: r.get(15)?,
        created_at: parse_rfc3339(&created).unwrap_or_default(),
        expires_at: parse_rfc3339(&expires).unwrap_or_default(),
        decided_at: decided.and_then(|d| parse_rfc3339(&d).ok()),
        note: r.get(14)?,
    })
}

pub struct ApprovalQueue<'a> {
    db: &'a Db,
}

impl<'a> ApprovalQueue<'a> {
    pub fn new(db: &'a Db) -> Self {
        ApprovalQueue { db }
    }

    pub fn submit(&self, a: &NewApproval, now: &Timestamp) -> Result<SubmitOutcome> {
        hatch_core::audit::json("approval.payload", &a.payload);
        hatch_core::audit::observe("approval.preview", &a.preview);
        if let Some(existing) = self.by_key(&a.idempotency_key)? {
            return Ok(SubmitOutcome::Existing(existing.id, existing.status));
        }
        let preview = hatch_core::secrets::redact(&a.preview);
        if preview != a.preview {
            return Err(Error::SecretRejected("approval content contains secret material; refusing to queue it".into()));
        }
        let id = ids::stable_id("apr", &[&a.idempotency_key]);
        self.db
            .conn()
            .execute(
                &format!("INSERT INTO approvals({COLS}) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'pending',?10,?11,?12,NULL,'',?13)"),
                params![
                    id,
                    a.idempotency_key,
                    a.kind,
                    a.class.as_str(),
                    a.title,
                    a.preview,
                    a.payload.to_string(),
                    hash_payload(&a.payload),
                    serde_json::to_string(&a.reasons)?,
                    a.origin,
                    to_rfc3339(now),
                    to_rfc3339(&(*now + a.ttl)),
                    a.turn_id,
                ],
            )
            .db()?;
        self.db.audit(&a.origin, "approval_requested", &format!("{id} kind={} title={}", a.kind, a.title))?;
        Ok(SubmitOutcome::Created(id))
    }

    pub fn get(&self, id: &str) -> Result<Approval> {
        self.db
            .conn()
            .query_row(&format!("SELECT {COLS} FROM approvals WHERE id = ?1"), params![id], row_to_approval)
            .optional()
            .db()?
            .ok_or_else(|| Error::NotFound(format!("approval {id}")))
    }

    pub fn by_key(&self, key: &str) -> Result<Option<Approval>> {
        self.db
            .conn()
            .query_row(&format!("SELECT {COLS} FROM approvals WHERE idempotency_key = ?1"), params![key], row_to_approval)
            .optional()
            .db()
    }

    /// Approvals with the given status (or all), newest first.
    pub fn list(&self, status: Option<ApprovalStatus>) -> Result<Vec<Approval>> {
        let conn = self.db.conn();
        let mut st = conn.prepare(&format!(
                "SELECT {COLS} FROM approvals WHERE (?1 IS NULL OR status = ?1) ORDER BY created_at DESC, id"
            ))
            .db()?;
        let rows = st.query_map(params![status.map(|s| s.as_str())], row_to_approval).db()?;
        rows.collect::<rusqlite::Result<Vec<_>>>().db()
    }

    /// Return the earliest active browser submission approval targeting
    /// `session`, if any.
    ///
    /// A `pending` approval is active only while `expires_at > now`, so a
    /// naturally expired approval does not keep a session locked even before
    /// `expire_due()` runs. An `approved` approval remains active until it
    /// finishes execution or is invalidated.
    pub fn active_browser_submit_for_session(
        &self,
        session: &str,
        now: &Timestamp,
    ) -> Result<Option<Approval>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {COLS} FROM approvals \
                 WHERE kind = 'browser_click' \
                   AND action_class = 'browser_submit' \
                   AND status IN ('pending', 'approved') \
                   AND json_extract(CASE WHEN json_valid(payload) THEN payload END, '$.session') = ?1 \
                 ORDER BY created_at ASC, rowid ASC"
            ))
            .db()?;
        let rows = st.query_map(params![session], row_to_approval).db()?;
        for row in rows {
            let approval = row.db()?;
            if approval.status == ApprovalStatus::Approved || approval.expires_at > *now {
                return Ok(Some(approval));
            }
        }
        Ok(None)
    }

    /// Return the latest executed browser submission approval targeting
    /// `session` within `origin`, if any.
    pub fn latest_executed_browser_submit_for_session(
        &self,
        origin: &str,
        session: &str,
    ) -> Result<Option<Approval>> {
        self.db
            .conn()
            .query_row(
                &format!(
                    "SELECT {COLS} FROM approvals \
                     WHERE origin = ?1 \
                       AND kind = 'browser_click' \
                       AND action_class = 'browser_submit' \
                       AND status = 'executed' \
                       AND json_extract(CASE WHEN json_valid(payload) THEN payload END, '$.session') = ?2 \
                     ORDER BY COALESCE(decided_at, created_at) DESC, rowid DESC LIMIT 1"
                ),
                params![origin, session],
                row_to_approval,
            )
            .optional()
            .db()
    }

    fn set_status(&self, id: &str, s: ApprovalStatus, note: &str, now: &Timestamp) -> Result<()> {
        self.db
            .conn()
            .execute(
                "UPDATE approvals SET status = ?2, note = ?3, decided_at = COALESCE(decided_at, ?4) WHERE id = ?1",
                params![id, s.as_str(), hatch_core::secrets::redact(note), to_rfc3339(now)],
            )
            .db()?;
        self.db.audit("approvals", s.as_str(), id)
    }

    /// Record the user's decision. Expired approvals become `Expired` regardless of the decision.
    pub fn decide(&self, id: &str, approve: bool, note: &str, now: &Timestamp) -> Result<ApprovalStatus> {
        let a = self.get(id)?;
        if a.status != ApprovalStatus::Pending {
            return Err(Error::Invalid(format!("approval {id} is already {}", a.status.as_str())));
        }
        let status = if a.expires_at <= *now {
            ApprovalStatus::Expired
        } else if approve {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Rejected
        };
        self.set_status(id, status, note, now)?;
        Ok(status)
    }

    pub fn mark_executed(&self, id: &str, result: &str, now: &Timestamp) -> Result<()> {
        self.set_status(id, ApprovalStatus::Executed, result, now)
    }

    pub fn mark_failed(&self, id: &str, error: &str, now: &Timestamp) -> Result<()> {
        self.set_status(id, ApprovalStatus::Failed, error, now)
    }

    /// Record that an attempted action ended with an unknown outcome.
    /// Unlike `mark_failed` this does not claim the action did not
    /// happen — only that nobody may drive it again without a human
    /// first reconciling it against the supplier.
    pub fn mark_needs_review(&self, id: &str, note: &str, now: &Timestamp) -> Result<()> {
        self.set_status(id, ApprovalStatus::NeedsReview, note, now)
    }

    /// M1 (§10.2): invalidate an approval a plan version moved past.
    /// Only `pending` or `approved` (not yet executed) approvals can be
    /// invalidated — an already-executed action cannot be un-happened,
    /// and a decided one keeps its decision. An invalidated approval
    /// can never be decided or executed afterwards.
    pub fn invalidate(&self, id: &str, note: &str, now: &Timestamp) -> Result<()> {
        let a = self.get(id)?;
        if !matches!(
            a.status,
            ApprovalStatus::Pending | ApprovalStatus::Approved
        ) {
            return Err(Error::Invalid(format!(
                "approval {id} is already {}, cannot invalidate",
                a.status.as_str()
            )));
        }
        self.set_status(id, ApprovalStatus::Invalidated, note, now)
    }

    /// Replace a pending approval with the newer proposal `by`: it is
    /// invalidated (never decided or executed afterwards) and marked so
    /// that the same action can be proposed again later as a new
    /// approval. Only a pending approval can be superseded; the check
    /// and the update are one statement, so a decision the user makes
    /// meanwhile is never overwritten.
    pub fn supersede(&self, id: &str, by: &str, now: &Timestamp) -> Result<()> {
        let changed = self
            .db
            .conn()
            .execute(
                "UPDATE approvals SET status = ?2, note = ?3, decided_at = COALESCE(decided_at, ?4) \
                 WHERE id = ?1 AND status = ?5",
                params![
                    id,
                    ApprovalStatus::Invalidated.as_str(),
                    hatch_core::secrets::redact(&format!("{SUPERSEDED_BY}{by}")),
                    to_rfc3339(now),
                    ApprovalStatus::Pending.as_str()
                ],
            )
            .db()?;
        if changed == 0 {
            let status = self.get(id)?.status;
            return Err(Error::Invalid(format!(
                "approval {id} is already {}, cannot supersede",
                status.as_str()
            )));
        }
        self.db.audit("approvals", ApprovalStatus::Invalidated.as_str(), id)
    }

    /// Void an approval whose basis is gone (e.g. its tool was withdrawn)
    /// without rewriting what already happened: when the action ledger
    /// shows the action ran (`done`), the approval is recorded as executed
    /// with the ledger's receipt; an attempt left `in_progress` goes to
    /// human review; only an approval never attempted is invalidated.
    /// Approvals no longer pending or approved are left alone. Returns the
    /// resulting status.
    pub fn void_unattempted(&self, id: &str, note: &str, now: &Timestamp) -> Result<ApprovalStatus> {
        let a = self.get(id)?;
        if !matches!(a.status, ApprovalStatus::Pending | ApprovalStatus::Approved) {
            return Ok(a.status);
        }
        let ledger = crate::ledger::ActionLedger::new(self.db);
        match ledger.status(&a.idempotency_key)?.as_deref() {
            Some("done") => {
                let receipt = ledger.result(&a.idempotency_key)?.unwrap_or_default();
                self.mark_executed(id, &format!("already done earlier: {receipt}"), now)?;
                Ok(ApprovalStatus::Executed)
            }
            Some("in_progress") => {
                self.mark_needs_review(
                    id,
                    &format!("{note}；但上一次执行在中途中断，无法确认是否已经生效，请人工核查"),
                    now,
                )?;
                Ok(ApprovalStatus::NeedsReview)
            }
            _ => {
                self.invalidate(id, note, now)?;
                Ok(ApprovalStatus::Invalidated)
            }
        }
    }

    /// Expire every pending approval past its deadline. Returns how many.
    pub fn expire_due(&self, now: &Timestamp) -> Result<usize> {
        let due: Vec<String> = self
            .list(Some(ApprovalStatus::Pending))?
            .into_iter()
            .filter(|a| a.expires_at <= *now)
            .map(|a| a.id)
            .collect();
        for id in &due {
            self.set_status(id, ApprovalStatus::Expired, "deadline passed", now)?;
        }
        Ok(due.len())
    }
}

#[cfg(test)]
#[path = "../tests/unit/approvals.rs"]
mod tests;
