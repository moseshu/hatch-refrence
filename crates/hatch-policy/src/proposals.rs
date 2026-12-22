//! T09: viewing and cancelling a proposal, beside revising it
//! ([`crate::revisions`]).
//!
//! **Viewing** answers for one exact approval id: that version as it was
//! submitted, where it sits among the versions of its logical operation,
//! what each version changed, and what its action actually did (read with
//! the shared rule, from the approval and its ledger entry). Every status
//! is the one that holds at the moment asked about: a version past its
//! deadline reads as expired before any sweep has recorded it. A caller
//! acting for a conversation or a run sees only its own proposals, and
//! cannot tell another's from a missing one.
//!
//! **Cancelling** withdraws one pending version because the caller no
//! longer wants it. It is its own event, with its own record and audit
//! entry: not the user's rejection, not a plan or a tool version moving
//! on, and never an undo. Only what is still waiting can be cancelled; an
//! approved, attempted or finished action keeps the status it has.
//!
//! A cancelled proposal ends `invalidated`, a status every reader
//! (including one that does not know this table) already treats as never
//! decided and never run. It keeps its idempotency key, as a rejected one
//! does: the same call repeated (a retry, a resumed turn) finds the
//! cancelled proposal instead of quietly proposing, or under a grant
//! running, what was just withdrawn.
//!
//! A step of a plan whose proposal is cancelled did not run, so it is not
//! done; the plan itself stays approved. A proposal a background task
//! waits on is not cancelled here: a voided approval does not wake the
//! task, which would wait for ever. The task is edited or cancelled
//! instead. Nor is the approval of a plan itself: the plan waits on that
//! one entry, and without it could be neither approved nor decided. The
//! plan is approved, rejected or edited instead.

use crate::approvals::{execution_record, ActionEffect, Approval, ApprovalQueue, ApprovalStatus, ExecutionRecord};
use crate::revisions::{latest_on, version_on};
use hatch_core::time::{parse_rfc3339, to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_store::{params, Connection, DbResultExt, OptionalExtension};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;

/// Note of a cancelled approval. For display only: whether an approval was
/// cancelled is read from its record ([`ApprovalQueue::cancellation_of`]).
const CANCELLED_NOTE: &str = "已按请求取消，未执行";

/// Kind of the approval that approves a plan as a whole. The plan store
/// submits and settles it; the queue only knows not to withdraw it.
pub const PLAN_APPROVAL_KIND: &str = "plan_approve";

/// How a version changed a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOp {
    Add,
    Remove,
    Replace,
}

/// One field a version changed from the one before it. A field that is
/// absent is told apart from one that is null: `op` says which it was, and
/// the absent side is left out when serialized.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FieldChange {
    /// JSON pointer into the payload (`/arguments/qty`).
    pub path: String,
    pub op: ChangeOp,
    /// `None`: the field was added.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
    /// `None`: the field was removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
}

/// One version of a logical operation.
#[derive(Clone, Debug, Serialize)]
pub struct VersionSummary {
    pub id: String,
    pub version: i64,
    pub status: ApprovalStatus,
    /// What its action did (see [`outcome_of`]).
    pub outcome: &'static str,
    pub cancelled: bool,
    pub created_at: Timestamp,
    /// What it changed from the version before it, secrets redacted.
    /// `None` for the first version, and when either payload no longer
    /// matches the hash it was submitted with (nothing true can be said).
    pub changes: Option<Vec<FieldChange>>,
}

/// The record of a cancellation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Cancellation {
    /// Who cancelled: the origin and turn the runtime vouched for.
    pub origin: String,
    pub turn_id: String,
    pub at: Timestamp,
}

/// One approval as proposed, and the operation it belongs to.
#[derive(Clone, Debug, Serialize)]
pub struct ProposalView {
    #[serde(flatten)]
    pub approval: Approval,
    pub payload_intact: bool,
    pub operation_id: String,
    pub version: i64,
    /// The operation's newest version: the only one still open, if any is.
    pub latest_id: String,
    /// What this version's action did (see [`outcome_of`]).
    pub outcome: &'static str,
    pub cancelled: Option<Cancellation>,
    /// Every version of the operation, oldest first.
    pub versions: Vec<VersionSummary>,
}

/// What a request to cancel came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cancelled {
    /// The pending version was withdrawn.
    Done,
    /// It had already been cancelled; nothing was written.
    Already,
    /// Nothing changed.
    Refused(CancelRefusal),
}

/// Why a cancellation was refused. Nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CancelRefusal {
    /// No such approval among the caller's own (another origin's is not
    /// told apart from a missing one).
    Unknown,
    /// Not the version the caller saw, or already revised.
    Stale { latest: i64 },
    /// Already decided, ended or run: cancelling undoes nothing.
    NotPending(ApprovalStatus),
    /// Past its deadline, even if no sweep has expired it yet.
    Expired,
    /// The action ledger holds an attempt of it.
    Attempted,
    /// A background task waits on it: edit or cancel the task.
    TaskBound,
    /// It approves a plan as a whole: approve, reject or edit the plan.
    PlanApproval,
}

impl CancelRefusal {
    /// A short stable code, for tool results and audit.
    pub fn code(&self) -> &'static str {
        match self {
            CancelRefusal::Unknown => "unknown",
            CancelRefusal::Stale { .. } => "stale_version",
            CancelRefusal::NotPending(_) => "not_pending",
            CancelRefusal::Expired => "expired",
            CancelRefusal::Attempted => "attempted",
            CancelRefusal::TaskBound => "task_bound",
            CancelRefusal::PlanApproval => "plan_approval",
        }
    }
}

/// What an action did, in one word: `waiting`, `not_run`, `applied`, or
/// `uncertain` (attempted, and what took effect must be checked; also an
/// attempt its approval never recorded).
pub fn outcome_of(record: ExecutionRecord) -> &'static str {
    match record {
        ExecutionRecord::Settled(ActionEffect::Waiting) => "waiting",
        ExecutionRecord::Settled(ActionEffect::NotRun) => "not_run",
        ExecutionRecord::Settled(ActionEffect::Applied) => "applied",
        ExecutionRecord::Settled(ActionEffect::Uncertain) | ExecutionRecord::Unrecorded(_) => "uncertain",
    }
}

/// Whether a background task waits on `approval_id`.
fn task_bound_on(c: &Connection, approval_id: &str) -> Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_approvals WHERE approval_id = ?1) \
             OR EXISTS(SELECT 1 FROM task_steps WHERE approval_id = ?1)",
        params![approval_id],
        |r| r.get(0),
    )
    .db()
}

fn cancellation_on(c: &Connection, approval_id: &str) -> Result<Option<Cancellation>> {
    let row: Option<(String, String, String)> = c
        .query_row(
            "SELECT origin, turn_id, created_at FROM approval_cancellations WHERE approval_id = ?1",
            params![approval_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .db()?;
    row.map(|(origin, turn_id, at)| Ok(Cancellation { origin, turn_id, at: parse_rfc3339(&at)? }))
        .transpose()
}

/// The ids of every version of `operation`, oldest first.
fn chain_on(c: &Connection, operation: &str) -> Result<Vec<String>> {
    let mut st = c
        .prepare("SELECT approval_id FROM approval_revisions WHERE operation_id = ?1 ORDER BY version")
        .db()?;
    let rows = st.query_map(params![operation], |r| r.get::<_, String>(0)).db()?;
    let mut ids = vec![operation.to_string()];
    for id in rows {
        ids.push(id.db()?);
    }
    Ok(ids)
}

/// `v` with every secret in it redacted, for showing a payload.
pub fn redacted(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), redacted(v))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(redacted).collect()),
        Value::String(s) => Value::String(hatch_core::secrets::redact(s)),
        other => {
            // A number can be a secret too (a card number).
            let text = other.to_string();
            let safe = hatch_core::secrets::redact(&text);
            if safe == text { other.clone() } else { Value::String(safe) }
        }
    }
}

/// The fields that differ between two payloads. Objects are compared field
/// by field; anything else, lists included, is one value.
fn diff(path: &str, before: Option<&Value>, after: Option<&Value>, out: &mut Vec<FieldChange>) {
    if before == after {
        return;
    }
    if let (Some(Value::Object(a)), Some(Value::Object(b))) = (before, after) {
        let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
        for key in keys {
            let step = key.replace('~', "~0").replace('/', "~1");
            diff(&format!("{path}/{step}"), a.get(key), b.get(key), out);
        }
        return;
    }
    out.push(FieldChange {
        path: path.to_string(),
        op: match (before, after) {
            (None, _) => ChangeOp::Add,
            (_, None) => ChangeOp::Remove,
            _ => ChangeOp::Replace,
        },
        before: before.map(redacted),
        after: after.map(redacted),
    });
}

impl ApprovalQueue<'_> {
    /// Approval `id` with the status it has at `now`.
    fn get_at(&self, id: &str, now: &Timestamp) -> Result<Approval> {
        let mut a = self.get(id)?;
        a.status = a.status_at(now);
        Ok(a)
    }

    /// Approval `id` and the operation it belongs to, as of `now`, for
    /// whoever may read the whole queue (the user's own CLI and API). A
    /// caller acting for one conversation or run uses
    /// [`view_proposal`](Self::view_proposal). Reads only: an expiry it
    /// shows is recorded by the next sweep or decision.
    pub fn proposal_history(&self, id: &str, now: &Timestamp) -> Result<ProposalView> {
        let db = self.db();
        // One transaction: the versions and their statuses are read as of
        // one moment, never half of a revision.
        db.transaction(|c| {
            let approval = self.get_at(id, now)?;
            let current = version_on(c, id)?;
            let mut versions: Vec<VersionSummary> = Vec::new();
            let mut previous: Option<Approval> = None;
            for (n, version_id) in chain_on(c, &current.operation)?.into_iter().enumerate() {
                let a = self.get_at(&version_id, now)?;
                let changes = previous
                    .as_ref()
                    .filter(|p| p.payload_intact() && a.payload_intact())
                    .map(|p| {
                        let mut out = Vec::new();
                        diff("", Some(&p.payload), Some(&a.payload), &mut out);
                        out
                    });
                versions.push(VersionSummary {
                    id: version_id.clone(),
                    version: n as i64 + 1,
                    status: a.status,
                    outcome: outcome_of(execution_record(db, &a)?),
                    cancelled: cancellation_on(c, &version_id)?.is_some(),
                    created_at: a.created_at,
                    changes,
                });
                previous = Some(a);
            }
            Ok(ProposalView {
                payload_intact: approval.payload_intact(),
                operation_id: current.operation,
                version: current.version,
                latest_id: versions.last().map(|v| v.id.clone()).unwrap_or_else(|| id.to_string()),
                outcome: outcome_of(execution_record(db, &approval)?),
                cancelled: cancellation_on(c, id)?,
                versions,
                approval,
            })
        })
    }

    /// [`proposal_history`](Self::proposal_history) for the caller `origin`
    /// (trusted: from the runtime, never from the model). `None` when it
    /// made no such proposal, whether or not another did.
    pub fn view_proposal(&self, id: &str, origin: &str, now: &Timestamp) -> Result<Option<ProposalView>> {
        match self.proposal_history(id, now) {
            Ok(v) if !origin.is_empty() && v.approval.origin == origin => Ok(Some(v)),
            Ok(_) | Err(Error::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The record of `id`'s cancellation, if it was cancelled.
    pub fn cancellation_of(&self, id: &str) -> Result<Option<Cancellation>> {
        cancellation_on(&self.db().conn(), id)
    }

    /// Withdraw the pending version `id`, last seen by the caller as
    /// `expected_version`. `origin` and `turn_id` are the caller's, from
    /// the runtime. Unlike a revision this may come from a later turn of
    /// the same origin: it adds no action, it only takes one away.
    ///
    /// One transaction: the status, the record and the audit entry change
    /// together or not at all, and a decision, a revision or an expiry that
    /// got there first stands.
    pub fn cancel_proposal(
        &self,
        id: &str,
        expected_version: i64,
        origin: &str,
        turn_id: &str,
        now: &Timestamp,
    ) -> Result<Cancelled> {
        let db = self.db();
        let refuse = |why| Ok(Cancelled::Refused(why));
        db.transaction(|c| {
            let a = match self.get(id) {
                Ok(a) if !origin.is_empty() && a.origin == origin => a,
                Ok(_) | Err(Error::NotFound(_)) => return refuse(CancelRefusal::Unknown),
                Err(e) => return Err(e),
            };
            if a.kind == PLAN_APPROVAL_KIND {
                return refuse(CancelRefusal::PlanApproval);
            }
            let current = version_on(c, id)?;
            let latest = latest_on(c, &current.operation)?;
            if current.version != latest || current.version != expected_version {
                return refuse(CancelRefusal::Stale { latest });
            }
            if cancellation_on(c, id)?.is_some() {
                return Ok(Cancelled::Already);
            }
            // The ledger is asked first: an attempt the approval never
            // recorded must not read as merely "still pending".
            if crate::ledger::ActionLedger::new(db).status(&a.idempotency_key)?.is_some() {
                return refuse(CancelRefusal::Attempted);
            }
            if a.status != ApprovalStatus::Pending {
                return refuse(CancelRefusal::NotPending(a.status));
            }
            if a.expires_at <= *now {
                return refuse(CancelRefusal::Expired);
            }
            if task_bound_on(c, id)? {
                return refuse(CancelRefusal::TaskBound);
            }
            // The write lock is held since the transaction began, so the
            // approval is still pending; a failed step rolls back the rest.
            if !self.transition(id, &[ApprovalStatus::Pending], ApprovalStatus::Invalidated, CANCELLED_NOTE, now)? {
                return Err(Error::Invalid(format!("approval {id} left pending mid-transaction")));
            }
            c.execute(
                "INSERT INTO approval_cancellations(approval_id, version, origin, turn_id, created_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![id, current.version, origin, turn_id, to_rfc3339(now)],
            )
            .db()?;
            db.audit(
                origin,
                "approval_cancelled",
                &format!("{id} operation={} v{}", current.operation, current.version),
            )?;
            Ok(Cancelled::Done)
        })
    }

    /// Why `id` is closed, when its proposer closed it: revised into a
    /// newer version, cancelled, or replaced by a newer proposal. `None`
    /// for any other ending. For telling whoever still holds the old id; a
    /// decision is never carried over to the newer version, which the user
    /// has to see first.
    pub fn closed_by_proposer(&self, id: &str, now: &Timestamp) -> Result<Option<String>> {
        if self.successor_of(id)?.is_some() {
            let latest = self.get_at(&self.latest_revision(id)?, now)?;
            let version = self.version_of(&latest.id)?.version;
            return Ok(Some(format!(
                "这一版已修订为 {}（第 {version} 版，状态 {}），请查看最新版后再决定",
                latest.id,
                latest.status.as_str()
            )));
        }
        if self.cancellation_of(id)?.is_some() {
            return Ok(Some("该提议已按请求取消，未执行".into()));
        }
        Ok(self.get(id)?.superseded_by().map(|by| format!("该提议已由新提议 {by} 取代")))
    }
}

#[cfg(test)]
#[path = "../tests/unit/proposals.rs"]
mod tests;
