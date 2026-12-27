//! Persistent claims on the steps of an approved plan.
//!
//! An approved plan authorizes each of its state-changing steps once. A
//! claim records which execution took a step, under which plan version,
//! with which arguments, and how far it got. It is taken atomically right
//! before the effect (directly, or by queueing an approval), so two turns
//! or two sessions cannot both carry out the same step, and a step that
//! is done cannot be done again under the same version.
//!
//! A claim held by an approval also carries that approval's authority:
//! the approval may only be approved or executed while the plan version
//! it was proposed under is still the approved one (see
//! [`StepClaims::stale_basis`]). The claim is bound to the approval in the
//! same transaction that inserts the approval ([`StepClaims::bind_approval`]
//! inside the dispatcher's submission), after checking the plan is still
//! current, so an approval proposed under a step never exists without its
//! basis, and a claim never points at an approval that is not there yet.
//!
//! Every entry point that carries out plan steps (the chat turn, the plan
//! runner, anything else that dispatches under a plan) takes and settles
//! these same claims, and reads them the same way: a claim held through
//! an approval stands for what that approval's action did, read with the
//! one rule in [`crate::approvals::effect_of`] (see [`effective`]). A
//! stored status is never trusted over its approval.
//!
//! The scope is opaque here except for one check: a `plan:<id>` scope is
//! current while that plan is approved (or executing) at the claimed
//! version, with the approved snapshot the claim was taken under.
//!
//! **Two identities.** The plan version says what is authorized now; the
//! claim (its execution id, and the approval it holds) is the logical
//! operation: whether that step's effect happened, is happening, or is
//! unknown. A new plan version that leaves a step unchanged keeps the
//! step's operation: [`StepClaims::advance`] moves its claim, under its
//! own identity, to the new version, so the step is never carried out a
//! second time because the plan around it changed. Only an approval still
//! waiting is not carried: it was consented to under the old version, so
//! it is voided and the step proposed again once the new one is approved.
//!
//! **Retry or another step.** Two steps may authorize the same call. A
//! call is the operation an earlier matching step already holds (a retry,
//! a replay, the same request from another session) unless that earlier
//! operation is known to have taken effect: then it is the next one. A
//! call never takes the next identical step while the earlier one is
//! waiting, running or unknown, and the same call again (same caller,
//! same call id) is the same operation even when it took effect.
//!
//! **Blocked by another operation.** A call under a step may be refused
//! before it runs because the identical action, carried out outside this
//! step (an earlier direct write of the same conversation), already took
//! effect or has an unknown outcome. Nothing ran for the step, so it gets
//! no attempt of its own: its claim is `blocked` and names that operation
//! ([`StepClaim::blocked_by`]), and what the step stands for follows it
//! ([`effective`]): while that operation is unsettled the step waits on
//! its reconciliation; once it is known not to have taken effect the step
//! is free; once it took effect the step stays blocked until a user says
//! it already covers the step ([`StepClaims::covered`]). Its receipt never
//! completes the step on its own, and a blocked step can never be released
//! to run while the operation it waits on stands: not by a reconciliation
//! of the step, and not by a new plan version, whether the step is kept,
//! reset, or redefined as the same action ([`StepClaims::advance`] carries
//! the block along). A blocked claim stands only for the action it was
//! refused for: a step redefined as another action is not held by it.

use crate::approvals::{effect_on, ActionEffect, ApprovalQueue};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_store::{params, Connection, Db, DbResultExt, OptionalExtension};

/// How far the execution holding a step got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimStatus {
    /// Taken right before the effect; the execution has not reported yet
    /// (or its process was lost).
    Claimed,
    /// Queued as an approval that is not yet decided or run.
    Awaiting,
    /// Carried out.
    Done,
    /// Attempted, with an unknown effect: it needs reconciliation.
    Unknown,
    /// Not attempted: refused before it ran because the identical action,
    /// carried out outside this step, took effect or has an unknown
    /// outcome ([`StepClaim::blocked_by`]).
    Blocked,
}

impl ClaimStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ClaimStatus::Claimed => "claimed",
            ClaimStatus::Awaiting => "awaiting",
            ClaimStatus::Done => "done",
            ClaimStatus::Unknown => "unknown",
            ClaimStatus::Blocked => "blocked",
        }
    }

    fn parse(s: &str) -> ClaimStatus {
        match s {
            "awaiting" => ClaimStatus::Awaiting,
            "done" => ClaimStatus::Done,
            "unknown" => ClaimStatus::Unknown,
            "blocked" => ClaimStatus::Blocked,
            _ => ClaimStatus::Claimed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepClaim {
    pub scope: String,
    pub version: i64,
    pub step_id: String,
    pub execution_id: String,
    pub arguments_digest: String,
    pub status: ClaimStatus,
    /// Empty when the step was carried out directly.
    pub approval_id: String,
    pub owner: String,
    /// The approved snapshot (`plans.approved_hash`) the claim was taken
    /// under; empty for a scope without one.
    pub basis: String,
    /// The caller's own id for the call that took the step (a model's
    /// tool-call id, a runner's step call); empty when it gave none.
    pub call_ref: String,
    /// The operation a blocked step waits on (a direct intent key,
    /// `direct:<execution>`); once a user said that operation covers the
    /// step, the done claim keeps it as its receipt. Empty otherwise.
    pub blocked_by: String,
}

/// The outcome of trying to claim one of a call's matching steps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    /// This step is now held by the execution.
    Taken(String),
    /// Every matching step is already held; the first one's claim.
    Held(Box<StepClaim>),
    /// The plan no longer authorizes actions at this version: why.
    Stale(String),
}

pub struct StepClaims<'a> {
    db: &'a Db,
}

const COLUMNS: &str =
    "scope,version,step_id,execution_id,arguments_digest,status,approval_id,owner,basis,call_ref,blocked_by";

fn row(r: &hatch_store::Row<'_>) -> hatch_store::rusqlite::Result<StepClaim> {
    Ok(StepClaim {
        scope: r.get(0)?,
        version: r.get(1)?,
        step_id: r.get(2)?,
        execution_id: r.get(3)?,
        arguments_digest: r.get(4)?,
        status: ClaimStatus::parse(&r.get::<_, String>(5)?),
        approval_id: r.get(6)?,
        owner: r.get(7)?,
        basis: r.get(8)?,
        call_ref: r.get(9)?,
        blocked_by: r.get(10)?,
    })
}

/// What [`StepClaims::advance`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Advanced {
    /// Steps whose operation moved to the new version under its own
    /// identity (done, running, or unknown).
    pub carried: Vec<String>,
    /// Approvals still waiting under the old version, now voided.
    pub voided: Vec<String>,
}

impl<'a> StepClaims<'a> {
    pub fn new(db: &'a Db) -> Self {
        StepClaims { db }
    }

    /// [`claim_call`](Self::claim_call) for a caller that has no id of
    /// its own for the call.
    #[allow(clippy::too_many_arguments)]
    pub fn claim(
        &self,
        scope: &str,
        version: i64,
        candidates: &[String],
        execution_id: &str,
        arguments_digest: &str,
        owner: &str,
        now: &Timestamp,
    ) -> Result<Claim> {
        self.claim_call(
            scope,
            version,
            candidates,
            execution_id,
            arguments_digest,
            owner,
            "",
            now,
        )
    }

    /// Take the first of `candidates` (steps of `scope` at `version` that
    /// this call matches, in plan order) that no execution holds. A step
    /// is free when it was never claimed, or when the approval that held
    /// it ended without running (rejected, expired, invalidated, or
    /// reconciled as not applied). The check and the claim are one
    /// transaction.
    ///
    /// A call is the same operation as an earlier candidate held with the
    /// same arguments, and gets that claim back (`Held`) instead of the
    /// next free step, unless that operation is known to have taken
    /// effect: while it waits, runs or is unknown, a second identical
    /// call is a retry of it, never another step. The same call again
    /// (same `owner`, same non-empty `call_ref`) is a replay of the
    /// operation it took even after that took effect.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_call(
        &self,
        scope: &str,
        version: i64,
        candidates: &[String],
        execution_id: &str,
        arguments_digest: &str,
        owner: &str,
        call_ref: &str,
        now: &Timestamp,
    ) -> Result<Claim> {
        self.claim_prepared(
            scope, version, candidates, execution_id, arguments_digest, owner, call_ref, now,
            |_| Ok(None),
        )
    }

    /// Once a free step is selected, prepare its direct intent under the
    /// same write lock. Return the prior operation's key to insert an
    /// already blocked claim. No intermediate runnable claim is visible.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_prepared(
        &self,
        scope: &str,
        version: i64,
        candidates: &[String],
        execution_id: &str,
        arguments_digest: &str,
        owner: &str,
        call_ref: &str,
        now: &Timestamp,
        prepare: impl FnOnce(&StepClaim) -> Result<Option<String>>,
    ) -> Result<Claim> {
        self.db.transaction(|c| {
            // The plan may have changed since the caller bound it: a
            // version or approval that is gone authorizes nothing new.
            if let Some(why) = scope_current(c, scope, version)? {
                return Ok(Claim::Stale(why));
            }
            let basis = approved_basis(c, scope)?;
            let mut first_free: Option<&String> = None;
            let mut first_held: Option<StepClaim> = None;
            // Phase 1: check every matching candidate so an earlier free
            // step never hides a later step holding the same operation (a
            // replay, or a waiting/running/unknown attempt).
            for step in candidates {
                let held = match get(c, scope, version, step)? {
                    Some(h) => effective(c, h)?,
                    None => None,
                };
                // A blocked claim stands only for the action it was refused
                // for: a call with other arguments (the step was redefined
                // in a later version) is not held by it.
                let held = held.filter(|h| {
                    h.status != ClaimStatus::Blocked || h.arguments_digest == arguments_digest
                });
                let Some(held) = held else {
                    if first_free.is_none() {
                        first_free = Some(step);
                    }
                    continue;
                };
                if same_operation(&held, arguments_digest, owner, call_ref) {
                    return Ok(Claim::Held(Box::new(held)));
                }
                if first_held.is_none() {
                    first_held = Some(held);
                }
            }
            // Phase 2: no candidate holds this operation; claim the first
            // free step, or report the first held one when none is free.
            if let Some(step) = first_free {
                let mut claim = StepClaim {
                    scope: scope.into(),
                    version,
                    step_id: step.clone(),
                    execution_id: execution_id.into(),
                    arguments_digest: arguments_digest.into(),
                    status: ClaimStatus::Claimed,
                    approval_id: String::new(),
                    owner: owner.into(),
                    basis,
                    call_ref: call_ref.into(),
                    blocked_by: String::new(),
                };
                if let Some(key) = prepare(&claim)? {
                    if key.is_empty() {
                        return Err(Error::Invalid("empty blocker key".into()));
                    }
                    claim.status = ClaimStatus::Blocked;
                    claim.blocked_by = key;
                }
                let inserted = c.execute(
                    "INSERT OR REPLACE INTO step_claims(scope,version,step_id,execution_id,arguments_digest,status,approval_id,owner,updated_at,basis,call_ref,blocked_by) \
                     VALUES(?1,?2,?3,?4,?5,?6,'',?7,?8,?9,?10,?11)",
                    params![scope, version, step, execution_id, arguments_digest, claim.status.as_str(),
                            owner, to_rfc3339(now), claim.basis, call_ref, claim.blocked_by],
                )
                .db()?;
                if inserted != 1 {
                    return Err(Error::Storage("step claim was not recorded".into()));
                }
                if claim.status == ClaimStatus::Blocked {
                    return Ok(Claim::Held(Box::new(claim)));
                }
                return Ok(Claim::Taken(step.clone()));
            }
            first_held
                .map(Box::new)
                .map(Claim::Held)
                .ok_or_else(|| Error::Invalid("no plan step to claim".into()))
        })
    }

    /// The execution's call was queued as `approval_id`: the step waits
    /// on it, and the approval carries the claim's authority.
    pub fn awaiting(&self, execution_id: &str, approval_id: &str, now: &Timestamp) -> Result<()> {
        self.set(execution_id, ClaimStatus::Awaiting, Some(approval_id), now)
    }

    /// The execution carried the step out (through `approval_id`, if any).
    pub fn done(
        &self,
        execution_id: &str,
        approval_id: Option<&str>,
        now: &Timestamp,
    ) -> Result<()> {
        self.set(execution_id, ClaimStatus::Done, approval_id, now)
    }

    /// The execution's effect is unknown (through `approval_id`, if any):
    /// the step stays held, for reconciliation.
    pub fn unknown(
        &self,
        execution_id: &str,
        approval_id: Option<&str>,
        now: &Timestamp,
    ) -> Result<()> {
        self.set(execution_id, ClaimStatus::Unknown, approval_id, now)
    }

    /// The execution's call was refused before it ran because the
    /// identical action carried out as `operation` (a direct intent key)
    /// took effect or has an unknown outcome. Nothing was attempted for
    /// the step: it waits on that operation (see the module docs), and is
    /// never reconciled as an attempt of its own. Only a claim this
    /// execution just took (`claimed`) becomes blocked.
    pub fn blocked(&self, execution_id: &str, operation: &str, now: &Timestamp) -> Result<()> {
        let n = self
            .db
            .conn()
            .execute(
                "UPDATE step_claims SET status='blocked', blocked_by=?2, updated_at=?3 \
                 WHERE execution_id=?1 AND status='claimed' AND approval_id=''",
                params![execution_id, operation, to_rfc3339(now)],
            )
            .db()?;
        if n != 1 {
            return Err(Error::Invalid(format!(
                "execution {execution_id} no longer holds a plan step it is carrying out"
            )));
        }
        Ok(())
    }

    /// A user says the operation a blocked step waits on, which took
    /// effect, already did what the step asks: the step is done, with that
    /// operation as its receipt. Only a step whose operation took effect
    /// can be covered; the caller checks that in the same transaction
    /// ([`blocker_state`]). Returns whether a claim changed.
    pub fn covered(&self, execution_id: &str, now: &Timestamp) -> Result<bool> {
        let n = self
            .db
            .conn()
            .execute(
                "UPDATE step_claims SET status='done', updated_at=?2 \
                 WHERE execution_id=?1 AND status='blocked' AND blocked_by<>''",
                params![execution_id, to_rfc3339(now)],
            )
            .db()?;
        Ok(n > 0)
    }

    /// Nothing ran under the claim (refused, declined before acting, or
    /// an earlier handling answered it): the step is free again.
    pub fn release(&self, execution_id: &str) -> Result<()> {
        self.db
            .conn()
            .execute(
                "DELETE FROM step_claims WHERE execution_id=?1 AND status IN ('claimed','awaiting')",
                params![execution_id],
            )
            .db()?;
        Ok(())
    }

    /// The claim an approval holds, if it was proposed under one.
    pub fn for_approval(&self, approval_id: &str) -> Result<Option<StepClaim>> {
        if approval_id.is_empty() {
            return Ok(None);
        }
        self.db
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM step_claims WHERE approval_id=?1"),
                params![approval_id],
                row,
            )
            .optional()
            .db()
    }

    /// Why an approval proposed under a plan step no longer has that
    /// authority: the plan is no longer approved at the version it was
    /// proposed under. `None` when it still has it, or when it was not
    /// proposed under a plan step.
    pub fn stale_basis(&self, approval_id: &str) -> Result<Option<String>> {
        let Some(claim) = self.for_approval(approval_id)? else {
            return Ok(None);
        };
        claim_current(&self.db.conn(), &claim)
    }

    /// Bind the execution's claim to the approval that carries it. Call
    /// it in the transaction that inserts the approval (the id is known
    /// from its key), so neither exists without the other. The plan must
    /// still authorize the claim's version: otherwise this refuses, and
    /// the approval is not inserted. `false` when another execution's
    /// claim already holds that approval (the same action, proposed
    /// again): one approval never holds two steps, and this execution's
    /// claim is left as it is, to be released.
    pub fn bind_approval(
        &self,
        execution_id: &str,
        approval_id: &str,
        now: &Timestamp,
    ) -> Result<bool> {
        self.db.transaction(|c| {
            let mine: Option<StepClaim> = c
                .query_row(
                    &format!("SELECT {COLUMNS} FROM step_claims WHERE execution_id=?1 AND status IN ('claimed','awaiting')"),
                    params![execution_id],
                    row,
                )
                .optional()
                .db()?;
            let Some(mine) = mine else {
                return Err(Error::Invalid(format!(
                    "execution {execution_id} no longer holds a plan step"
                )));
            };
            if let Some(why) = claim_current(c, &mine)? {
                return Err(Error::Denied(format!(
                    "the approved plan no longer authorizes this action ({why}); it was not queued"
                )));
            }
            let other: Option<String> = c
                .query_row(
                    "SELECT execution_id FROM step_claims WHERE approval_id=?1 AND execution_id<>?2",
                    params![approval_id, execution_id],
                    |r| r.get(0),
                )
                .optional()
                .db()?;
            if other.is_some() {
                return Ok(false);
            }
            let n = c
                .execute(
                    "UPDATE step_claims SET status='awaiting', approval_id=?2, updated_at=?3 \
                     WHERE execution_id=?1 AND status IN ('claimed','awaiting')",
                    params![execution_id, approval_id, to_rfc3339(now)],
                )
                .db()?;
            if n == 0 {
                return Err(Error::Invalid(format!(
                    "execution {execution_id} no longer holds a plan step"
                )));
            }
            Ok(true)
        })
    }

    /// Record on the claim an approval holds what its action did, read
    /// with the shared rule: applied → done, uncertain → unknown (held for
    /// reconciliation); still waiting → unchanged. Ended without running
    /// (rejected, expired, voided) → unchanged too: the step is free to
    /// claim again ([`effective`] reads it so), and the claim keeps the
    /// approval that ended it, so an entry point that finds the step can
    /// say why instead of proposing a rejected action again on its own.
    pub fn settle_from_approval(&self, approval_id: &str, now: &Timestamp) -> Result<()> {
        let Some(claim) = self.for_approval(approval_id)? else {
            return Ok(());
        };
        match ApprovalQueue::new(self.db).effect(approval_id)? {
            ActionEffect::Waiting | ActionEffect::NotRun => Ok(()),
            ActionEffect::Applied => self.set(&claim.execution_id, ClaimStatus::Done, None, now),
            ActionEffect::Uncertain => {
                self.set(&claim.execution_id, ClaimStatus::Unknown, None, now)
            }
        }
    }

    /// A user reconciled the approval that holds a step: `applied` makes
    /// the step done; otherwise nothing took effect and the step is free
    /// again. This is the one transition that frees a step held with an
    /// unknown outcome, and only a reconciliation (an authorized account
    /// of what happened, see [`crate::reconciliation`]) makes it; a step
    /// already done is never undone. Returns whether a claim changed.
    pub fn reconciled_approval(
        &self,
        approval_id: &str,
        applied: bool,
        now: &Timestamp,
    ) -> Result<bool> {
        if approval_id.is_empty() {
            return Ok(false);
        }
        let conn = self.db.conn();
        let n = if applied {
            conn.execute(
                "UPDATE step_claims SET status='done', updated_at=?2 \
                 WHERE approval_id=?1 AND status IN ('claimed','awaiting','unknown')",
                params![approval_id, to_rfc3339(now)],
            )
        } else {
            conn.execute(
                "DELETE FROM step_claims WHERE approval_id=?1 AND status IN ('claimed','awaiting','unknown')",
                params![approval_id],
            )
        }
        .db()?;
        Ok(n > 0)
    }

    /// A user reconciled the execution: `applied` makes the step done;
    /// otherwise nothing took effect and the step is free again. Only a
    /// claim whose outcome is unknown can be reconciled (a running one is
    /// first declared [`interrupted`](Self::interrupted)).
    pub fn reconciled(&self, execution_id: &str, applied: bool, now: &Timestamp) -> Result<bool> {
        let n = if applied {
            self.db
                .conn()
                .execute(
                    "UPDATE step_claims SET status='done', updated_at=?2 WHERE execution_id=?1 AND status='unknown'",
                    params![execution_id, to_rfc3339(now)],
                )
                .db()?
        } else {
            self.db
                .conn()
                .execute(
                    "DELETE FROM step_claims WHERE execution_id=?1 AND status='unknown'",
                    params![execution_id],
                )
                .db()?
        };
        Ok(n > 0)
    }

    /// The execution's process is known to be gone before it reported:
    /// a step it was carrying out has an unknown outcome. So does a step
    /// bound to an approval that does not exist (left by a process that
    /// stopped between the two before they were written together).
    pub fn interrupted(&self, execution_id: &str, now: &Timestamp) -> Result<bool> {
        let n = self
            .db
            .conn()
            .execute(
                "UPDATE step_claims SET status='unknown', updated_at=?2 WHERE execution_id=?1 \
                 AND (status='claimed' OR (status='awaiting' AND approval_id<>'' \
                      AND NOT EXISTS(SELECT 1 FROM approvals a WHERE a.id=step_claims.approval_id)))",
                params![execution_id, to_rfc3339(now)],
            )
            .db()?;
        Ok(n > 0)
    }

    /// Move `scope`'s operations from plan version `from` to `to` (the
    /// caller has just committed `to`), in one transaction:
    ///
    /// * an approval still waiting under `from` is voided (with
    ///   [`ApprovalQueue::void_unattempted`], so one that ran meanwhile is
    ///   recorded as it ran): it was consented to under the old version,
    ///   and the step is proposed again once the new one is approved;
    /// * a step not in `changed` keeps its operation: a claim that is
    ///   done, running or unknown moves to `to` under its own identity
    ///   (execution, approval, receipt), so the step is not carried out
    ///   again and an unknown effect stays held for reconciliation;
    /// * a step in `changed` is carried out afresh under `to`; its old
    ///   claim stays with `from`. A changed step whose effect is running
    ///   or unknown is refused, and nothing moves: the new definition
    ///   must not run while the old one may be taking effect.
    /// * a blocked step moves to `to` whether it changed or not, as long as
    ///   the operation it waits on stands: a new version proves nothing
    ///   about that operation, so the step redefined as the same action
    ///   still waits on it (a step redefined as another action is not held
    ///   by it, see [`Self::claim_call`]).
    pub fn advance(
        &self,
        scope: &str,
        from: i64,
        to: i64,
        changed: &[String],
        now: &Timestamp,
    ) -> Result<Advanced> {
        self.db.transaction(|c| {
            let stored = {
                let mut st = c
                    .prepare(&format!(
                        "SELECT {COLUMNS} FROM step_claims WHERE scope=?1 AND version=?2 ORDER BY step_id"
                    ))
                    .db()?;
                let rows = st.query_map(params![scope, from], row).db()?;
                rows.collect::<std::result::Result<Vec<_>, _>>().db()?
            };
            let queue = ApprovalQueue::new(self.db);
            let mut out = Advanced::default();
            for claim in stored {
                // An approval still waiting under the old version: void it
                // (or record what it did, if it ran meanwhile).
                if !claim.approval_id.is_empty()
                    && effect_on(c, &claim.approval_id)? == Some(ActionEffect::Waiting)
                {
                    let note = format!("计划已变更为 v{to}，此审批已失效，需在新版本下重新提出");
                    let ended = queue.void_unattempted(&claim.approval_id, &note, now)?;
                    if ended == crate::approvals::ApprovalStatus::Invalidated {
                        out.voided.push(claim.approval_id.clone());
                    }
                }
                // What the claim stands for now; `None`: its step is free.
                let Some(h) = effective(c, claim)? else {
                    continue;
                };
                if changed.contains(&h.step_id) && h.status != ClaimStatus::Blocked {
                    if h.status != ClaimStatus::Done {
                        return Err(Error::Conflict(format!(
                            "step {} is {}: its effect must be settled before the step is changed (reconcile `{}` first); nothing was changed",
                            h.step_id,
                            match h.status {
                                ClaimStatus::Claimed => "still being carried out",
                                _ => "attempted with an unknown outcome",
                            },
                            if h.approval_id.is_empty() { &h.execution_id } else { &h.approval_id },
                        )));
                    }
                    continue;
                }
                // Done, running, unknown, blocked by an operation that
                // stands, or bound to an approval that is missing (nothing
                // proves it never ran): the operation stays with its step.
                c.execute(
                    "UPDATE step_claims SET version=?4, updated_at=?5 WHERE scope=?1 AND version=?2 AND step_id=?3",
                    params![scope, from, h.step_id, to, to_rfc3339(now)],
                )
                .db()?;
                out.carried.push(h.step_id);
            }
            Ok(out)
        })
    }

    /// The claim on one step as stored, if any. Use [`effective_step`]
    /// (or [`effective`]) to read what it stands for.
    ///
    /// [`effective_step`]: Self::effective_step
    pub fn step(&self, scope: &str, version: i64, step_id: &str) -> Result<Option<StepClaim>> {
        get(&self.db.conn(), scope, version, step_id)
    }

    /// The claim holding one step, read with the shared rule; `None` when
    /// the step is free.
    pub fn effective_step(
        &self,
        scope: &str,
        version: i64,
        step_id: &str,
    ) -> Result<Option<StepClaim>> {
        let conn = self.db.conn();
        match get(&conn, scope, version, step_id)? {
            Some(c) => effective(&conn, c),
            None => Ok(None),
        }
    }

    /// The claim an execution holds, as stored.
    pub fn by_execution(&self, execution_id: &str) -> Result<Option<StepClaim>> {
        self.db
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM step_claims WHERE execution_id=?1"),
                params![execution_id],
                row,
            )
            .optional()
            .db()
    }

    /// Every step held under `scope` at `version`, read with the shared
    /// rule: the plan's persistent progress, whichever entry point carried
    /// each step out. A step whose approval ended without running is free
    /// and not listed.
    pub fn progress(&self, scope: &str, version: i64) -> Result<Vec<StepClaim>> {
        let conn = self.db.conn();
        let stored = {
            let mut st = conn
                .prepare(&format!(
                    "SELECT {COLUMNS} FROM step_claims WHERE scope=?1 AND version=?2 ORDER BY step_id"
                ))
                .db()?;
            let rows = st.query_map(params![scope, version], row).db()?;
            rows.collect::<std::result::Result<Vec<_>, _>>().db()?
        };
        let mut out = Vec::with_capacity(stored.len());
        for c in stored {
            if let Some(c) = effective(&conn, c)? {
                out.push(c);
            }
        }
        Ok(out)
    }

    /// Steps carried out directly (no approval) whose execution has not
    /// settled: running, or its process lost (`claimed`), or ended with an
    /// unknown outcome (`unknown`); and steps bound to an approval that
    /// does not exist. Each waits for a user to reconcile it by its
    /// execution id. Oldest first. A blocked step was never attempted and
    /// is not listed (see [`Self::blocked_steps`]).
    pub fn unsettled(&self) -> Result<Vec<StepClaim>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {COLUMNS} FROM step_claims WHERE \
                 (approval_id='' AND status IN ('claimed','unknown')) \
                 OR (approval_id<>'' AND status IN ('claimed','awaiting','unknown') \
                     AND NOT EXISTS(SELECT 1 FROM approvals a WHERE a.id=step_claims.approval_id)) \
                 ORDER BY updated_at, rowid"
            ))
            .db()?;
        let rows = st.query_map([], row).db()?;
        rows.collect::<std::result::Result<Vec<_>, _>>().db()
    }

    /// Blocked steps (see the module docs), each with the state of the
    /// operation it waits on; a step whose operation is gone (known not to
    /// have taken effect) is free and not listed. Oldest first.
    pub fn blocked_steps(&self) -> Result<Vec<(StepClaim, Blocker)>> {
        let conn = self.db.conn();
        let stored = {
            let mut st = conn
                .prepare(&format!(
                    "SELECT {COLUMNS} FROM step_claims WHERE status='blocked' ORDER BY updated_at, rowid"
                ))
                .db()?;
            let rows = st.query_map([], row).db()?;
            rows.collect::<std::result::Result<Vec<_>, _>>().db()?
        };
        let mut out = Vec::with_capacity(stored.len());
        for c in stored {
            match blocker_state(&conn, &c.blocked_by)? {
                Blocker::Gone => {}
                state => out.push((c, state)),
            }
        }
        Ok(out)
    }

    fn set(
        &self,
        execution_id: &str,
        status: ClaimStatus,
        approval_id: Option<&str>,
        now: &Timestamp,
    ) -> Result<()> {
        self.db
            .conn()
            .execute(
                "UPDATE step_claims SET status=?2, approval_id=COALESCE(?3, approval_id), updated_at=?4 \
                 WHERE execution_id=?1",
                params![execution_id, status.as_str(), approval_id, to_rfc3339(now)],
            )
            .db()?;
        Ok(())
    }
}

fn get(c: &Connection, scope: &str, version: i64, step: &str) -> Result<Option<StepClaim>> {
    c.query_row(
        &format!("SELECT {COLUMNS} FROM step_claims WHERE scope=?1 AND version=?2 AND step_id=?3"),
        params![scope, version, step],
        row,
    )
    .optional()
    .db()
}

/// Where the operation a blocked step waits on stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocker {
    /// Running, or ended with an unknown outcome: it waits for
    /// reconciliation, and so does the step.
    Unsettled,
    /// It took effect (by its receipt, or by a user's account).
    Applied,
    /// There is no such operation any more: it was released (nothing took
    /// effect) or reconciled as not applied. The step is free.
    Gone,
}

/// Where the direct operation keyed `operation` stands (see [`Blocker`]),
/// read from its intent record.
pub fn blocker_state(c: &Connection, operation: &str) -> Result<Blocker> {
    if operation.is_empty() {
        return Ok(Blocker::Gone);
    }
    let phases: Vec<String> = {
        let mut st = c
            .prepare("SELECT phase FROM verification_runs WHERE version=0 AND step_id=?1")
            .db()?;
        let rows = st.query_map(params![operation], |r| r.get(0)).db()?;
        rows.collect::<std::result::Result<Vec<_>, _>>().db()?
    };
    Ok(if phases.is_empty() {
        Blocker::Gone
    } else if phases
        .iter()
        .any(|p| matches!(p.as_str(), "dispatching" | "unknown"))
    {
        Blocker::Unsettled
    } else {
        Blocker::Applied
    })
}

/// Whether a call (`digest`, by `owner` with `call_ref`) is the operation
/// `held` already stands for (see [`StepClaims::claim_call`]).
fn same_operation(held: &StepClaim, digest: &str, owner: &str, call_ref: &str) -> bool {
    if held.arguments_digest != digest {
        return false;
    }
    held.status != ClaimStatus::Done
        || (!call_ref.is_empty() && held.owner == owner && held.call_ref == call_ref)
}

/// The approved snapshot of a `plan:<id>` scope (empty otherwise).
fn approved_basis(c: &Connection, scope: &str) -> Result<String> {
    let Some(plan_id) = scope.strip_prefix("plan:") else {
        return Ok(String::new());
    };
    Ok(c
        .query_row(
            "SELECT approved_hash FROM plans WHERE id=?1",
            params![plan_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .db()?
        .unwrap_or_default())
}

/// Why `claim` no longer carries authority: its scope is not current at
/// its version ([`scope_current`]), or the plan's approved snapshot is no
/// longer the one it was taken under. `None` while it still does.
pub fn claim_current(c: &Connection, claim: &StepClaim) -> Result<Option<String>> {
    if let Some(why) = scope_current(c, &claim.scope, claim.version)? {
        return Ok(Some(why));
    }
    if claim.basis.is_empty() {
        return Ok(None);
    }
    let now = approved_basis(c, &claim.scope)?;
    Ok((now != claim.basis).then(|| {
        format!(
            "{} was approved again with different steps since this was proposed",
            claim.scope
        )
    }))
}

/// What a stored claim stands for, read with the shared rule; `None` when
/// it no longer holds its step. A claim held through an approval follows
/// that approval's action ([`crate::approvals::effect_of`]): waiting →
/// awaiting, applied → done, uncertain → unknown, ended without running →
/// free. The stored status may lag behind (a decision made elsewhere, a
/// process that stopped before settling it); the approval decides. A claim
/// whose approval does not exist keeps its step: nothing proves it never
/// ran, so only a reconciliation frees it. A blocked claim follows the
/// operation it waits on (see the module docs). A claim with no approval
/// is what it says.
pub fn effective(c: &Connection, claim: StepClaim) -> Result<Option<StepClaim>> {
    // A blocked step follows the operation it waits on: free once that is
    // known not to have taken effect, blocked otherwise.
    if claim.status == ClaimStatus::Blocked {
        return Ok(match blocker_state(c, &claim.blocked_by)? {
            Blocker::Gone => None,
            _ => Some(claim),
        });
    }
    if claim.approval_id.is_empty() {
        return Ok(Some(claim));
    }
    let status = match effect_on(c, &claim.approval_id)? {
        None => return Ok(Some(claim)),
        Some(ActionEffect::NotRun) => return Ok(None),
        Some(ActionEffect::Waiting) => ClaimStatus::Awaiting,
        Some(ActionEffect::Applied) => ClaimStatus::Done,
        Some(ActionEffect::Uncertain) => ClaimStatus::Unknown,
    };
    Ok(Some(StepClaim { status, ..claim }))
}

/// Why `scope` at `version` no longer authorizes actions; `None` while it
/// does. A `plan:<id>` scope is current while that plan is approved or
/// executing at exactly that version.
pub fn scope_current(c: &Connection, scope: &str, version: i64) -> Result<Option<String>> {
    let Some(plan_id) = scope.strip_prefix("plan:") else {
        return Ok(Some(format!("unknown authorization scope {scope}")));
    };
    let state: Option<(i64, String)> = c
        .query_row(
            "SELECT version,status FROM plans WHERE id=?1",
            params![plan_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .db()?;
    Ok(match state {
        Some((v, s)) if v == version && matches!(s.as_str(), "approved" | "executing") => None,
        Some((v, s)) if v == version => Some(format!("plan {plan_id} is {s}, no longer approved")),
        Some((v, _)) => Some(format!(
            "plan {plan_id} changed (version {version} → {v}) since this was proposed"
        )),
        None => Some(format!("plan {plan_id} no longer exists")),
    })
}

/// The scope name of a plan.
pub fn plan_scope(plan_id: &str) -> String {
    format!("plan:{plan_id}")
}

/// Ensure an approval being approved still has the authority it was
/// proposed under; if not, invalidate it. Returns why, when it did.
pub fn void_if_stale(db: &Db, approval_id: &str, now: &Timestamp) -> Result<Option<String>> {
    let claims = StepClaims::new(db);
    let Some(why) = claims.stale_basis(approval_id)? else {
        return Ok(None);
    };
    let note = format!("授权依据已失效：{why}");
    match ApprovalQueue::new(db).invalidate(approval_id, &note, now) {
        Ok(()) | Err(Error::Invalid(_)) => {}
        Err(e) => return Err(e),
    }
    claims.settle_from_approval(approval_id, now)?;
    Ok(Some(why))
}

#[cfg(test)]
#[path = "../tests/unit/step_claims.rs"]
mod tests;
