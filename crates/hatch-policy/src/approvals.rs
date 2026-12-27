//! Asynchronous approval queue.
//!
//! Approvals are events, not blocking prompts: an action that needs consent is
//! written here and the workflow/agent carries on. The user decides later
//! (`hatch approvals approve <id>`), and an executor runs the *stored* payload —
//! exactly what the user saw. A stored approval is never edited: a pending
//! one is revised into a new version (see `revisions`), anything else is
//! rejected and proposed again. Expired approvals never execute.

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

/// Note prefix of an approval a user reconciled as not applied: its
/// attempt changed nothing, so the same action may be proposed again.
pub const RECONCILED_NOT_APPLIED: &str = "用户对账：未生效";

impl Approval {
    /// The approval that replaced this one, when a newer proposal
    /// superseded it. Its action is free to be proposed again.
    pub fn superseded_by(&self) -> Option<&str> {
        if self.status != ApprovalStatus::Invalidated {
            return None;
        }
        self.note.strip_prefix(SUPERSEDED_BY)
    }

    /// The status as of `now`: a pending approval past its deadline is
    /// expired, whether or not a sweep ([`ApprovalQueue::expire_due`]) has
    /// recorded it yet. For showing an approval; it writes nothing.
    pub fn status_at(&self, now: &Timestamp) -> ApprovalStatus {
        if self.status == ApprovalStatus::Pending && self.expires_at <= *now {
            ApprovalStatus::Expired
        } else {
            self.status
        }
    }

    /// The approval no longer holds its action: a newer proposal
    /// superseded it, or a user reconciled its attempt as not applied.
    /// Proposing the same action again takes a new key.
    pub fn released(&self) -> bool {
        self.superseded_by().is_some()
            || (self.status == ApprovalStatus::Failed
                && self.note.starts_with(RECONCILED_NOT_APPLIED))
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

    /// The database this queue writes to (for sibling modules that
    /// extend the queue, such as `revisions`).
    pub(crate) fn db(&self) -> &'a Db {
        self.db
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
        let id = Self::id_for_key(&a.idempotency_key);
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

    /// The id an approval with this idempotency key has, or will have
    /// once submitted. Lets a caller bind what authorizes the approval
    /// (see `StepClaims::bind_approval`) in the transaction that inserts
    /// it, so neither exists without the other.
    pub fn id_for_key(key: &str) -> String {
        ids::stable_id("apr", &[key])
    }

    /// What this approval's action did (see [`ActionEffect`]).
    pub fn effect(&self, id: &str) -> Result<ActionEffect> {
        action_effect(self.db, &self.get(id)?)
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

    /// An approval of action `kind` keyed `base_key` or one of its scoped
    /// keys (`{base_key}#…`), or another attempt at the operation of one
    /// (see [`ApprovalQueue::operation_attempts`]: a correction may use
    /// another tool or other arguments, and so another key), whose effect
    /// nobody knows yet: approved and not finished, or attempted with an
    /// unknown outcome ([`ActionEffect::Uncertain`]). Pending, refused and
    /// finished ones are settled. The first such approval, if any, looking
    /// from the oldest one of the action, of the conversation
    /// `origin` belongs to; of any origin for `None`, and then the caller
    /// must not name it to a conversation that may not be its own.
    pub fn unsettled_attempt(
        &self,
        kind: &str,
        base_key: &str,
        origin: Option<&str>,
    ) -> Result<Option<Approval>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {COLS} FROM approvals WHERE kind = ?1 AND (idempotency_key = ?2 \
                 OR substr(idempotency_key, 1, length(?2) + 1) = ?2 || '#') \
                 ORDER BY created_at, id"
            ))
            .db()?;
        let rows = st
            .query_map(params![kind, base_key], row_to_approval)
            .db()?
            .collect::<rusqlite::Result<Vec<_>>>()
            .db()?;
        for a in rows {
            if origin.is_some_and(|origin| !ids::same_conversation(&a.origin, origin)) {
                continue;
            }
            for attempt in self.operation_attempts(&a.id)? {
                if attempt.status == ApprovalStatus::Approved
                    || action_effect(self.db, &attempt)? == ActionEffect::Uncertain
                {
                    return Ok(Some(attempt));
                }
            }
        }
        Ok(None)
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

    /// Every approval requested by exactly `origin` (one run of a
    /// recurring origin, see `hatch_core::ids::run_origin`), oldest first:
    /// what that run proposed and what became of each proposal.
    pub fn for_origin(&self, origin: &str) -> Result<Vec<Approval>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {COLS} FROM approvals WHERE origin = ?1 ORDER BY created_at, rowid"
            ))
            .db()?;
        let rows = st.query_map(params![origin], row_to_approval).db()?;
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

    /// Move `id` to `to` only while its status is one of `from`. The check
    /// and the write are one statement, so two writers (a user deciding,
    /// the agent superseding, a sweep expiring) can never both win: the
    /// loser sees `false` and the winner's status stands.
    pub(crate) fn transition(
        &self,
        id: &str,
        from: &[ApprovalStatus],
        to: ApprovalStatus,
        note: &str,
        now: &Timestamp,
    ) -> Result<bool> {
        // The statuses are fixed identifiers, never user input.
        let allowed: Vec<String> = from.iter().map(|s| format!("'{}'", s.as_str())).collect();
        let changed = self
            .db
            .conn()
            .execute(
                &format!(
                    "UPDATE approvals SET status = ?2, note = ?3, decided_at = COALESCE(decided_at, ?4) \
                     WHERE id = ?1 AND status IN ({})",
                    allowed.join(", ")
                ),
                params![id, to.as_str(), hatch_core::secrets::redact(note), to_rfc3339(now)],
            )
            .db()?;
        if changed > 0 {
            self.db.audit("approvals", to.as_str(), id)?;
        }
        Ok(changed > 0)
    }

    /// The error for a transition another writer got to first.
    fn already(&self, id: &str, action: &str) -> Error {
        match self.get(id) {
            Ok(a) => Error::Invalid(format!("approval {id} is already {}{action}", a.status.as_str())),
            Err(e) => e,
        }
    }

    /// Record the user's decision. Expired approvals become `Expired` regardless of the decision.
    /// Only a pending approval can be decided, checked in the same
    /// statement that records the decision.
    pub fn decide(&self, id: &str, approve: bool, note: &str, now: &Timestamp) -> Result<ApprovalStatus> {
        let a = self.get(id)?;
        if a.status != ApprovalStatus::Pending {
            return Err(Error::Invalid(format!("approval {id} is already {}", a.status.as_str())));
        }
        // An approval proposed under a plan step carries that plan
        // version's authority: approving it after the plan changed or
        // lost its approval voids it instead.
        let stale = if approve && a.expires_at > *now {
            crate::step_claims::StepClaims::new(self.db).stale_basis(id)?
        } else {
            None
        };
        let (status, note) = if a.expires_at <= *now {
            (ApprovalStatus::Expired, note.to_string())
        } else if let Some(why) = stale {
            (ApprovalStatus::Invalidated, format!("授权依据已失效：{why}"))
        } else if approve {
            (ApprovalStatus::Approved, note.to_string())
        } else {
            (ApprovalStatus::Rejected, note.to_string())
        };
        if !self.transition(id, &[ApprovalStatus::Pending], status, &note, now)? {
            return Err(self.already(id, ""));
        }
        // A decision that ends the approval without running it frees the
        // plan step it held.
        if status != ApprovalStatus::Approved {
            crate::step_claims::StepClaims::new(self.db).settle_from_approval(id, now)?;
        }
        Ok(status)
    }

    /// A user reconciled an attempt whose outcome was uncertain (see
    /// [`ActionEffect::Uncertain`]) against the supplier. `applied`
    /// records it as executed and done, keeping its identity (it is not
    /// run again); otherwise it is recorded as failed and not run, so the
    /// same action may be proposed again ([`Approval::released`]). The
    /// plan step it held settles with it.
    ///
    /// One transaction: the decision record, the ledger entry, the
    /// approval, the plan step and the audit entry change together or not
    /// at all, so an interruption leaves the attempt as uncertain as it
    /// was and the same reconciliation can simply be made again. The same
    /// decision made twice is `AlreadySettled`; the opposite one is
    /// refused (see [`crate::reconciliation`]). A caller that settles
    /// more records of its own (an intent record, a verification row)
    /// opens the enclosing transaction itself.
    pub fn reconcile(
        &self,
        id: &str,
        applied: bool,
        note: &str,
        now: &Timestamp,
    ) -> Result<crate::reconciliation::Reconciled> {
        self.db.transaction(|c| {
            let a = self.get(id)?;
            match crate::reconciliation::decision(c, id)? {
                Some(prior) if prior == applied => {
                    // Finish what an earlier, partial settlement may have
                    // left: a step still held under the approval.
                    crate::step_claims::StepClaims::new(self.db)
                        .reconciled_approval(id, applied, now)?;
                    return Ok(crate::reconciliation::Reconciled::AlreadySettled);
                }
                // The opposite decision: `record` refuses it below.
                Some(_) => {}
                None if action_effect(self.db, &a)? != ActionEffect::Uncertain => {
                    return Err(Error::Invalid(format!(
                        "approval {id} ({}) has no uncertain outcome to reconcile",
                        a.status.as_str()
                    )));
                }
                None => {}
            }
            crate::reconciliation::record(c, id, applied, note, now)?;
            let ledger = crate::ledger::ActionLedger::new(self.db);
            let (to, note) = if applied {
                ledger.complete(&a.idempotency_key, note, now)?;
                (ApprovalStatus::Executed, format!("用户对账：已生效 {note}"))
            } else {
                ledger.fail(&a.idempotency_key, note, now)?;
                (ApprovalStatus::Failed, format!("{RECONCILED_NOT_APPLIED} {note}"))
            };
            if !self.transition(id, &[a.status], to, note.trim(), now)? {
                return Err(self.already(id, ", cannot reconcile"));
            }
            crate::step_claims::StepClaims::new(self.db).reconciled_approval(id, applied, now)?;
            self.db.audit(
                &a.origin,
                "approval_reconciled",
                &format!("{id} {}", if applied { "applied" } else { "not_applied" }),
            )?;
            Ok(crate::reconciliation::Reconciled::Settled)
        })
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
        let from = [ApprovalStatus::Pending, ApprovalStatus::Approved];
        if !self.transition(id, &from, ApprovalStatus::Invalidated, note, now)? {
            return Err(self.already(id, ", cannot invalidate"));
        }
        Ok(())
    }

    /// Replace a pending approval with the newer proposal `by`: it is
    /// invalidated (never decided or executed afterwards) and marked so
    /// that the same action can be proposed again later as a new
    /// approval. Only a pending approval can be superseded; the check
    /// and the update are one statement, so a decision the user makes
    /// meanwhile is never overwritten.
    pub fn supersede(&self, id: &str, by: &str, now: &Timestamp) -> Result<()> {
        let note = format!("{SUPERSEDED_BY}{by}");
        if !self.transition(id, &[ApprovalStatus::Pending], ApprovalStatus::Invalidated, &note, now)? {
            return Err(self.already(id, ", cannot supersede"));
        }
        Ok(())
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
            Some("done" | crate::ledger::REPORTED_ERROR) => {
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
            // Decided meanwhile by someone else: that status stands.
            _ => match self.invalidate(id, note, now) {
                Ok(()) => Ok(ApprovalStatus::Invalidated),
                Err(Error::Invalid(_)) => Ok(self.get(id)?.status),
                Err(e) => Err(e),
            },
        }
    }

    /// Expire every pending approval past its deadline. Returns how many.
    /// One decided after the list was read keeps its decision.
    pub fn expire_due(&self, now: &Timestamp) -> Result<usize> {
        let due: Vec<String> = self
            .list(Some(ApprovalStatus::Pending))?
            .into_iter()
            .filter(|a| a.expires_at <= *now)
            .map(|a| a.id)
            .collect();
        let mut expired = 0;
        for id in &due {
            if self.transition(id, &[ApprovalStatus::Pending], ApprovalStatus::Expired, "deadline passed", now)? {
                expired += 1;
            }
        }
        Ok(expired)
    }
}

#[cfg(test)]
#[path = "../tests/unit/approvals.rs"]
mod tests;

/// What an approval's action did to the world. The one reading of an
/// approval and its ledger entry that every consumer shares: plan
/// coverage, step claims, plan runs and the turn loop's facts. An action
/// that was attempted is never read as "not run" because it reported an
/// error: only a refusal before the executor attempted it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionEffect {
    /// Not decided yet, or approved and not yet run.
    Waiting,
    /// Ended without running anything: rejected, expired, voided, or
    /// refused before the executor attempted it.
    NotRun,
    /// Ran, and its executor reported success.
    Applied,
    /// Attempted, and nobody can tell what (or how much) took effect:
    /// an unknown outcome, an error reply, an executor error, or an
    /// attempt that never closed.
    Uncertain,
}

/// [`ActionEffect`] of `a`, read from its status and its ledger entry.
pub fn action_effect(db: &Db, a: &Approval) -> Result<ActionEffect> {
    let ledger = crate::ledger::ActionLedger::new(db).status(&a.idempotency_key)?;
    Ok(effect_of(a.status, ledger.as_deref()))
}

/// [`ActionEffect`] of approval `id` on an open connection (inside a
/// transaction); `None` when there is no such approval.
pub(crate) fn effect_on(c: &hatch_store::Connection, id: &str) -> Result<Option<ActionEffect>> {
    let row: Option<(String, Option<String>)> = c
        .query_row(
            "SELECT a.status, l.status FROM approvals a \
             LEFT JOIN action_ledger l ON l.idempotency_key = a.idempotency_key WHERE a.id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .db()?;
    row.map(|(status, ledger)| Ok(effect_of(ApprovalStatus::parse(&status)?, ledger.as_deref())))
        .transpose()
}

/// The rule itself: an approval's status and its ledger status.
pub fn effect_of(status: ApprovalStatus, ledger: Option<&str>) -> ActionEffect {
    match status {
        ApprovalStatus::Pending | ApprovalStatus::Approved => ActionEffect::Waiting,
        ApprovalStatus::Rejected | ApprovalStatus::Expired | ApprovalStatus::Invalidated => {
            ActionEffect::NotRun
        }
        ApprovalStatus::NeedsReview => ActionEffect::Uncertain,
        // Ran: what it reported decides. A legacy row with no ledger
        // entry ran before the ledger existed and counts as applied.
        ApprovalStatus::Executed => match ledger {
            Some("done") | None => ActionEffect::Applied,
            Some(_) => ActionEffect::Uncertain,
        },
        // Failed before the ledger recorded an attempt, or the executor
        // closed the attempt as not attempted (`failed`): nothing ran.
        // An attempt that reported an error, or never closed, may have.
        ApprovalStatus::Failed => match ledger {
            None | Some("failed") => ActionEffect::NotRun,
            Some(_) => ActionEffect::Uncertain,
        },
    }
}

/// How an approval's execution stands as recorded, for reporting it to a
/// person or a model. Refines [`ActionEffect`] where the approval and the
/// ledger disagree: an approval still `approved` although its executor
/// already began, finished or reported an error, because the approval's
/// own update after the attempt was lost. Reporting only: gating, plan
/// coverage and step claims keep [`effect_of`], so a lost update neither
/// closes a step nor reopens execution; restoring the approval's status
/// is a separate path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionRecord {
    /// Approval and ledger agree: the shared reading.
    Settled(ActionEffect),
    /// Approved, and the ledger holds an attempt the approval never recorded.
    Unrecorded(LedgerAttempt),
}

/// What the ledger says of an attempt its approval never recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerAttempt {
    /// Begun and not closed: it may have taken effect.
    Started,
    /// Its executor reported success.
    Succeeded,
    /// Its executor's reply reported an error: no proof nothing changed.
    ReportedError,
}

/// [`ExecutionRecord`] of `a`, read from its status and its ledger entry.
pub fn execution_record(db: &Db, a: &Approval) -> Result<ExecutionRecord> {
    let ledger = crate::ledger::ActionLedger::new(db).status(&a.idempotency_key)?;
    Ok(execution_record_of(a.status, ledger.as_deref()))
}

/// The rule of [`execution_record`]. Only an approved action can carry an
/// unrecorded attempt; a ledger closed as `failed` delivered nothing and
/// leaves the approval waiting for its retry.
pub fn execution_record_of(status: ApprovalStatus, ledger: Option<&str>) -> ExecutionRecord {
    match (status, ledger) {
        (ApprovalStatus::Approved, Some("done")) => ExecutionRecord::Unrecorded(LedgerAttempt::Succeeded),
        (ApprovalStatus::Approved, Some(crate::ledger::REPORTED_ERROR)) => {
            ExecutionRecord::Unrecorded(LedgerAttempt::ReportedError)
        }
        (ApprovalStatus::Approved, Some(other)) if other != "failed" => {
            ExecutionRecord::Unrecorded(LedgerAttempt::Started)
        }
        _ => ExecutionRecord::Settled(effect_of(status, ledger)),
    }
}
