//! T09: explicit revision of a pending proposal.
//!
//! A user who changes their mind about an action still waiting for
//! approval ("make it 150, not 200") gets a new version of that one
//! logical operation, never a second operation beside it and never an
//! edit of what they may already be reading. Revising replaces the
//! pending version with a new immutable approval in one transaction:
//! the new version is queued, the old one is invalidated (so it can
//! never be decided or executed afterwards), and the link between them
//! is recorded. Any failure rolls all of it back.
//!
//! What may be revised is decided here from trusted records only: the
//! caller's origin and turn come from the runtime, never from the model,
//! and the version the caller saw must still be the current one. A
//! revision never runs anything: the new version always waits for the
//! user, whatever grants or autonomy would let a fresh proposal run, and
//! it inherits no decision from the old one.
//!
//! The caller also proves the new proposal acts on the same target as the
//! revised one (the same connector operation, the same calendar, …): two
//! actions of one kind and class can still be different operations, and
//! only the code that executes them can tell. When it cannot, the revision
//! is refused.
//!
//! Out of scope for this first version: proposals bound to a plan step or
//! a task (their plan must be re-confirmed first), proposals from another
//! turn, and anything already attempted. Each is refused, not guessed.

use crate::approvals::{hash_payload, Approval, ApprovalQueue, ApprovalStatus, NewApproval, SubmitOutcome, SUPERSEDED_BY};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{ids, Error, Result};
use hatch_store::{params, Connection, DbResultExt, OptionalExtension};

/// Where one approval sits among the versions of its logical operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalVersion {
    /// The logical operation: the id of its first version.
    pub operation: String,
    /// 1 for an approval never revised from another.
    pub version: i64,
    /// The version this one revised, if any.
    pub previous: Option<String>,
}

/// A request to replace one pending version with a new proposal.
#[derive(Clone, Debug)]
pub struct RevisionRequest {
    /// The approval (one exact version) being revised.
    pub approval_id: String,
    /// The version the caller last saw. A revision against any other
    /// version is refused as stale.
    pub expected_version: i64,
    /// The caller's durable identity for this request. Retrying the
    /// same request returns the version it created; it never creates
    /// another.
    pub request_id: String,
    /// Trusted: the origin of the caller (`chat:<session>`, …), from the
    /// runtime.
    pub origin: String,
    /// Trusted: the turn of the caller, from the runtime.
    pub turn_id: String,
    /// The tool's own key for the new action, before any scoping: while
    /// an attempt at that action (on this key or a key scoped from it,
    /// from any origin) is approved and running or has an unknown
    /// outcome, no revision may propose it.
    pub action_key: String,
    /// The complete new proposal, built by the tool from the complete
    /// new arguments, with the idempotency key the caller resolved.
    /// Its origin and turn are replaced by the trusted ones above.
    pub proposal: NewApproval,
}

/// What a revision request came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Revised {
    /// A new pending version replaced the revised one.
    Created { id: String, operation: String, version: i64 },
    /// This exact request was already applied: the version it created.
    Replayed { id: String, operation: String, version: i64 },
    /// Nothing changed.
    Refused(RevisionRefusal),
}

/// Why a revision was refused. Nothing was written in any of these cases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RevisionRefusal {
    /// No such approval among the caller's own. Also the answer for an
    /// approval of another origin, so nothing about it leaks.
    Unknown,
    /// The approval belongs to another turn, or the caller has no turn.
    OtherTurn,
    /// The caller did not see the current version, or the version it
    /// names was already revised.
    Stale { latest: i64 },
    /// No longer pending (decided, expired, invalidated, run).
    NotPending(ApprovalStatus),
    /// Past its deadline, even if no sweep has expired it yet.
    Expired,
    /// The action ledger holds an attempt of it: what may have happened
    /// cannot be revised away.
    Attempted,
    /// Bound to a plan step or a task: the plan has to be re-confirmed
    /// before one of its proposals changes.
    Bound,
    /// The new proposal is another kind or class of action, or acts on
    /// another target (or one its executor cannot identify).
    DifferentAction,
    /// The stored payload of the revised version no longer matches the
    /// hash it was submitted with. It is kept as it is, for review.
    Damaged,
    /// The new proposal is the same as the revised one.
    Unchanged,
    /// The same action as the new proposal is being attempted elsewhere
    /// and nobody knows yet whether it took effect.
    Unsettled,
    /// The new arguments do not fit the tool's input schema.
    InvalidArguments(String),
    /// The new proposal's key already holds another approval: it is not
    /// this operation's to take.
    KeyTaken,
    /// This request id was already used for another revision.
    RequestReused,
    /// Policy denies the new proposal.
    Denied(String),
    /// The call cannot be a revision (no approval-backed tool, a
    /// correction or an operation marker mixed in, …).
    NotRevisable(String),
}

impl RevisionRefusal {
    /// A short stable code, for tool results and audit.
    pub fn code(&self) -> &'static str {
        match self {
            RevisionRefusal::Unknown => "unknown",
            RevisionRefusal::OtherTurn => "other_turn",
            RevisionRefusal::Stale { .. } => "stale_version",
            RevisionRefusal::NotPending(_) => "not_pending",
            RevisionRefusal::Expired => "expired",
            RevisionRefusal::Attempted => "attempted",
            RevisionRefusal::Bound => "bound",
            RevisionRefusal::DifferentAction => "different_action",
            RevisionRefusal::Damaged => "damaged",
            RevisionRefusal::Unchanged => "unchanged",
            RevisionRefusal::Unsettled => "unsettled",
            RevisionRefusal::InvalidArguments(_) => "invalid_arguments",
            RevisionRefusal::KeyTaken => "key_taken",
            RevisionRefusal::RequestReused => "request_reused",
            RevisionRefusal::Denied(_) => "denied",
            RevisionRefusal::NotRevisable(_) => "not_revisable",
        }
    }
}

/// The version row of `approval_id`, if it was revised from another.
fn revision_row(c: &Connection, approval_id: &str) -> Result<Option<ProposalVersion>> {
    c.query_row(
        "SELECT operation_id, version, previous_id FROM approval_revisions WHERE approval_id = ?1",
        params![approval_id],
        |r| {
            Ok(ProposalVersion {
                operation: r.get(0)?,
                version: r.get(1)?,
                previous: Some(r.get(2)?),
            })
        },
    )
    .optional()
    .db()
}

pub(crate) fn version_on(c: &Connection, approval_id: &str) -> Result<ProposalVersion> {
    Ok(revision_row(c, approval_id)?.unwrap_or_else(|| ProposalVersion {
        operation: approval_id.to_string(),
        version: 1,
        previous: None,
    }))
}

pub(crate) fn latest_on(c: &Connection, operation: &str) -> Result<i64> {
    let latest: Option<i64> = c
        .query_row(
            "SELECT MAX(version) FROM approval_revisions WHERE operation_id = ?1",
            params![operation],
            |r| r.get(0),
        )
        .db()?;
    Ok(latest.unwrap_or(1))
}

/// Whether a plan step, a plan or a task holds `approval_id`.
fn bound_on(c: &Connection, approval_id: &str) -> Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM step_claims WHERE approval_id = ?1) \
             OR EXISTS(SELECT 1 FROM task_approvals WHERE approval_id = ?1) \
             OR EXISTS(SELECT 1 FROM plan_steps WHERE approval_id = ?1) \
             OR EXISTS(SELECT 1 FROM task_steps WHERE approval_id = ?1)",
        params![approval_id],
        |r| r.get(0),
    )
    .db()
}

/// The key a request is remembered by: scoped to its origin, so a request
/// id another caller chose can neither replay nor block this one's.
fn request_key(origin: &str, request_id: &str) -> String {
    ids::digest(&["approval-revision", origin, request_id])
}

/// What the request asked for, so a retry can be told from a reuse.
fn request_hash(req: &RevisionRequest) -> String {
    ids::digest(&[
        &req.approval_id,
        &req.expected_version.to_string(),
        &req.proposal.kind,
        req.proposal.class.as_str(),
        &hash_payload(&req.proposal.payload),
    ])
}

impl<'a> ApprovalQueue<'a> {
    /// Where `approval_id` sits among its operation's versions. An
    /// approval never revised from another is version 1 of its own
    /// operation.
    pub fn version_of(&self, approval_id: &str) -> Result<ProposalVersion> {
        self.get(approval_id)?;
        version_on(&self.db().conn(), approval_id)
    }

    /// The approval that revised `approval_id`, if any.
    pub fn successor_of(&self, approval_id: &str) -> Result<Option<String>> {
        self.db()
            .conn()
            .query_row(
                "SELECT approval_id FROM approval_revisions WHERE previous_id = ?1",
                params![approval_id],
                |r| r.get(0),
            )
            .optional()
            .db()
    }

    /// The newest version of the operation `approval_id` belongs to, by
    /// following its successors (itself when never revised).
    pub fn latest_revision(&self, approval_id: &str) -> Result<String> {
        let mut id = approval_id.to_string();
        // The chain is acyclic (each version has one previous and one
        // successor at most, and is newer than both); the bound only
        // guards against a corrupted table.
        for _ in 0..10_000 {
            match self.successor_of(&id)? {
                Some(next) => id = next,
                None => return Ok(id),
            }
        }
        Err(Error::Invalid(format!("revision chain of {approval_id} does not end")))
    }

    /// Replace the pending version `req.approval_id` with `req.proposal`,
    /// atomically (see the module docs). `same_target` tells whether the
    /// new proposal acts on the same target as the revised approval; it is
    /// asked only once the caller is known to own that approval. Refusals
    /// write nothing; an error from the store rolls back whatever this
    /// call wrote.
    pub fn revise(
        &self,
        req: &RevisionRequest,
        now: &Timestamp,
        same_target: &dyn Fn(&Approval, &NewApproval) -> bool,
    ) -> Result<Revised> {
        let db = self.db();
        db.transaction(|c| {
            // Ownership first: nothing, not even a replayed result, is
            // returned to a caller outside the revised approval's scope.
            let old = match self.get(&req.approval_id) {
                Ok(a) if a.origin == req.origin => a,
                Ok(_) | Err(Error::NotFound(_)) => {
                    return Ok(Revised::Refused(RevisionRefusal::Unknown))
                }
                Err(e) => return Err(e),
            };
            if req.turn_id.is_empty() || old.turn_id != req.turn_id {
                return Ok(Revised::Refused(RevisionRefusal::OtherTurn));
            }
            let key = request_key(&req.origin, &req.request_id);
            let hash = request_hash(req);
            // A retry of an applied request returns what it created.
            let seen: Option<(String, String)> = c
                .query_row(
                    "SELECT approval_id, request_hash FROM approval_revisions WHERE request_key = ?1",
                    params![key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .db()?;
            if let Some((id, seen_hash)) = seen {
                if seen_hash != hash {
                    return Ok(Revised::Refused(RevisionRefusal::RequestReused));
                }
                let v = version_on(c, &id)?;
                return Ok(Revised::Replayed { id, operation: v.operation, version: v.version });
            }
            let current = version_on(c, &old.id)?;
            let has_successor: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM approval_revisions WHERE previous_id = ?1)",
                    params![old.id],
                    |r| r.get(0),
                )
                .db()?;
            if has_successor || current.version != req.expected_version {
                let latest = latest_on(c, &current.operation)?;
                return Ok(Revised::Refused(RevisionRefusal::Stale { latest }));
            }
            if old.status != ApprovalStatus::Pending {
                return Ok(Revised::Refused(RevisionRefusal::NotPending(old.status)));
            }
            if old.expires_at <= *now {
                return Ok(Revised::Refused(RevisionRefusal::Expired));
            }
            if !old.payload_intact() {
                return Ok(Revised::Refused(RevisionRefusal::Damaged));
            }
            if crate::ledger::ActionLedger::new(db).status(&old.idempotency_key)?.is_some() {
                return Ok(Revised::Refused(RevisionRefusal::Attempted));
            }
            if bound_on(c, &old.id)? {
                return Ok(Revised::Refused(RevisionRefusal::Bound));
            }
            let mut proposal = req.proposal.clone();
            proposal.origin.clone_from(&req.origin);
            proposal.turn_id.clone_from(&req.turn_id);
            if proposal.kind != old.kind
                || proposal.class != old.class
                || !same_target(&old, &proposal)
            {
                return Ok(Revised::Refused(RevisionRefusal::DifferentAction));
            }
            if hash_payload(&proposal.payload) == old.payload_hash {
                return Ok(Revised::Refused(RevisionRefusal::Unchanged));
            }
            // Asked only of a caller who owns the revised approval, and
            // answered without naming the attempt: it may be another
            // conversation's.
            if self.unsettled_attempt(&proposal.kind, &req.action_key, None)?.is_some() {
                return Ok(Revised::Refused(RevisionRefusal::Unsettled));
            }
            if self.by_key(&proposal.idempotency_key)?.is_some() {
                return Ok(Revised::Refused(RevisionRefusal::KeyTaken));
            }

            // Every write below commits together or not at all. The write
            // lock is held since the transaction began, so nothing read
            // above can have changed; a failed step is an error and rolls
            // the rest back.
            let id = match self.submit(&proposal, now)? {
                SubmitOutcome::Created(id) => id,
                SubmitOutcome::Existing(..) => {
                    return Err(Error::Invalid("revision key was taken mid-transaction".into()))
                }
            };
            let note = format!("{SUPERSEDED_BY}{id}");
            if !self.transition(&old.id, &[ApprovalStatus::Pending], ApprovalStatus::Invalidated, &note, now)? {
                return Err(Error::Invalid(format!(
                    "approval {} left pending mid-transaction",
                    old.id
                )));
            }
            let version = current.version + 1;
            c.execute(
                "INSERT INTO approval_revisions(approval_id, operation_id, version, previous_id, request_key, request_hash, created_at) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![id, current.operation, version, old.id, key, hash, to_rfc3339(now)],
            )
            .db()?;
            db.audit(
                &req.origin,
                "approval_revised",
                &format!("{} -> {id} operation={} v{version}", old.id, current.operation),
            )?;
            Ok(Revised::Created { id, operation: current.operation.clone(), version })
        })
    }
}

#[cfg(test)]
#[path = "../tests/unit/revisions.rs"]
mod tests;
