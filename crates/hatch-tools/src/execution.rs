//! The protocol every entry point follows to carry out a step of an
//! approved plan: the chat turn bound to a plan, the plan runner, and
//! anything else that dispatches under one.
//!
//! 1. **admit** — right before the call runs or is queued (dispatch's
//!    `before_run` hook), a state-changing call takes one free step it
//!    matches, durably ([`hatch_policy::StepClaims::claim`]). The claim is
//!    the execution's identity: dispatch binds a queued approval to it in
//!    the transaction that inserts the approval, and a direct intent
//!    record uses it as its key, so reconciling either one (or the bare
//!    execution id, for an entry point that keeps no intent record)
//!    settles the step (`hatch_plan::reconcile`).
//! 2. **dispatch** — the tool runs, or an approval is queued or run.
//! 3. **settle** — what the call did is recorded on the claim with one
//!    rule: through an approval, the approval and its ledger entry decide
//!    ([`hatch_policy::effect_of`]); directly, the effect dispatch
//!    observed decides. Applied → done; uncertain → unknown (held for
//!    reconciliation); nothing ran → released (through an approval, the
//!    claim keeps the approval that ended it and holds nothing); queued →
//!    awaiting.
//!
//! No entry point keeps its own notion of "this step is done": each reads
//! the claims through [`hatch_policy::step_claims::effective`].

use crate::dispatch_facts::{DispatchFacts, DispatchOutcome, EffectStatus};
use hatch_core::time::Timestamp;
use hatch_core::{Error, Result};
use hatch_policy::{ActionClass, Claim, ClaimStatus, StepClaim, StepClaims};
use hatch_store::Db;

/// The plan steps a call may be carried out under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepScope {
    /// The authorization scope (`plan:<id>`, see [`hatch_policy::plan_scope`]).
    pub scope: String,
    /// The plan version that authorizes the call.
    pub version: i64,
    /// The steps that authorize exactly this call, in plan order.
    pub candidates: Vec<String>,
    /// Digest of the call's canonical arguments.
    pub arguments_digest: String,
    /// Who carries it out (`chat:<session>`, `plan:<id>`, ...).
    pub owner: String,
    /// The caller's own id for this call (a model's tool-call id), or
    /// empty. Evidence only: the same call again from the same owner is a
    /// replay of the operation it took (see
    /// [`hatch_policy::StepClaims::claim_call`]); it never names an
    /// operation on its own.
    pub call_ref: String,
}

/// What authorizes a call that is about to run or be queued, returned by
/// dispatch's `before_run` hook: the execution holding its plan step, if
/// any. Dispatch binds a queued approval to that execution in the
/// transaction that inserts the approval.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunBasis {
    /// A chat turn with no request for another attempt must not create
    /// a fresh approval for the same failed write, even via another tool.
    pub suppress_retry: bool,
    pub step_claim: Option<String>,
}

/// Whether a call may go ahead under its plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    /// It may: with the step it now holds, if it needed one.
    Run(RunBasis),
    /// Every step that authorizes it is already held: the first one.
    Held(Box<StepClaim>),
    /// The plan no longer authorizes actions at this version: why.
    Stale(String),
}

/// Admit a call of `class` under `step` (`None`: not under a plan). Only
/// a state-changing call takes a step; a read needs none.
pub fn admit(
    db: &Db,
    step: Option<&StepScope>,
    class: ActionClass,
    now: &Timestamp,
) -> Result<Admission> {
    admit_prepared(db, step, class, now, |_| Ok(None))
}

/// Prepare an intent only after selecting its step. A blocker returned
/// for that step is committed in place of a runnable claim.
pub fn admit_prepared(
    db: &Db,
    step: Option<&StepScope>,
    class: ActionClass,
    now: &Timestamp,
    prepare: impl FnOnce(Option<&StepClaim>) -> Result<Option<String>>,
) -> Result<Admission> {
    let Some(step) = step.filter(|_| class.changes_state()) else {
        prepare(None)?;
        return Ok(Admission::Run(RunBasis::default()));
    };
    let execution = hatch_core::ids::random_id("exec");
    Ok(
        match StepClaims::new(db).claim_prepared(
            &step.scope,
            step.version,
            &step.candidates,
            &execution,
            &step.arguments_digest,
            &step.owner,
            &step.call_ref,
            now,
            |claim| prepare(Some(claim)),
        )? {
            Claim::Taken(_) => Admission::Run(RunBasis {
                step_claim: Some(execution),
                ..Default::default()
            }),
            Claim::Held(h) => Admission::Held(h),
            Claim::Stale(why) => Admission::Stale(why),
        },
    )
}

/// The refusal a call that was not admitted gets, naming what holds it.
pub fn refusal(admission: &Admission, tool: &str) -> Option<Error> {
    match admission {
        Admission::Run(_) => None,
        Admission::Held(h) => Some(Error::Invalid(format!(
            "step {} of the approved plan is already {}, so `{tool}` was neither run nor queued again; check its state instead, and if it has to be done again, that needs a revised plan{}",
            h.step_id,
            held_state(h),
            if h.status == ClaimStatus::Done {
                ""
            } else {
                ". A further step of the plan with the same action is only carried out after this one has taken effect"
            }
        ))),
        Admission::Stale(why) => Some(Error::Denied(format!(
            "the approved plan no longer authorizes actions ({why}), so `{tool}` was neither run nor queued; the plan needs the user's re-approval first"
        ))),
    }
}

/// How far the execution holding a step got, in words.
pub fn held_state(h: &StepClaim) -> String {
    match h.status {
        ClaimStatus::Done => "carried out".to_string(),
        ClaimStatus::Awaiting => format!("waiting for approval {}", h.approval_id),
        ClaimStatus::Unknown => format!(
            "attempted with an unknown outcome (reconcile it with `hatch approvals settle {}`)",
            settle_subject(h)
        ),
        ClaimStatus::Claimed => format!("being carried out by {}", h.owner),
        ClaimStatus::Blocked => format!(
            "held without being carried out: the identical action {} was already carried out outside this step, or its outcome is unknown, and running it again could apply it twice",
            h.blocked_by
        ),
    }
}

/// Record on the claim `execution` holds what the call did (see the
/// module docs for the rule).
pub fn settle(db: &Db, execution: &str, facts: &DispatchFacts, now: &Timestamp) -> Result<()> {
    let claims = StepClaims::new(db);
    match (&facts.outcome, facts.approval_id.as_deref()) {
        // Queued: dispatch bound the claim to the approval before it was
        // inserted, unless the approval already held another step (the
        // same action proposed again), which keeps it.
        (DispatchOutcome::PendingApproval, Some(id)) => match claims.for_approval(id)? {
            Some(c) if c.execution_id == execution => Ok(()),
            _ => claims.release(execution),
        },
        // An earlier handling answered it: nothing ran now.
        (DispatchOutcome::AlreadyHandled(_), _) => claims.release(execution),
        (_, Some(id)) => match claims.for_approval(id)? {
            Some(c) if c.execution_id == execution => claims.settle_from_approval(id, now),
            _ => claims.release(execution),
        },
        (_, None) => match facts.effect {
            EffectStatus::Applied => claims.done(execution, None, now),
            EffectStatus::PartiallyApplied | EffectStatus::Unknown => {
                claims.unknown(execution, None, now)
            }
            EffectStatus::NoEffect => claims.release(execution),
        },
    }
}

/// The execution id a direct intent record keyed `key` shares with its
/// step claim (see [`intent_key`]).
pub fn execution_of_intent(key: &str) -> Option<&str> {
    key.strip_prefix("direct:")
}

/// The key of the direct intent record for `execution`: reconciling the
/// record reconciles the step the same execution holds.
pub fn intent_key(execution: &str) -> String {
    format!("direct:{execution}")
}

/// What a user names to reconcile the step `h` holds: its approval when
/// it went through one, otherwise its execution.
pub fn settle_subject(h: &StepClaim) -> &str {
    if h.approval_id.is_empty() {
        &h.execution_id
    } else {
        &h.approval_id
    }
}

#[cfg(test)]
#[path = "../tests/unit/execution.rs"]
mod tests;
