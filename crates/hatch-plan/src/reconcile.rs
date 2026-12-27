//! Reconciling actions whose outcome is unknown: one entry for every
//! entry point that carries actions out.
//!
//! An action that was attempted and whose effect nobody can tell is held:
//! it is never run again until a user checks it against the supplier and
//! says whether it took effect. What they name is either
//!
//! * an **approval** whose attempt is uncertain, or
//! * an **execution** (`exec_…`, or a direct intent key `direct:<id>`):
//!   an action carried out directly, recorded by the chat turn as an
//!   intent, by the plan runner only as the plan step it holds, or both.
//!
//! [`reconcile`] settles every record the action left in one transaction
//! (the decision itself, the ledger entry and approval, the intent
//! record, the plan step's claim and its dispatch record, the audit
//! entry), so an interruption leaves it exactly as uncertain as before and
//! the same command can be run again. The same decision made twice is
//! `AlreadySettled`; the opposite one is refused
//! ([`hatch_policy::reconciliation`]).
//!
//! A plan step **blocked** by another operation (refused before it ran
//! because the identical action carried out outside it took effect or has
//! an unknown outcome, see [`hatch_policy::step_claims`]) was never
//! attempted, so it is not an action of its own to account for: it
//! follows the operation it waits on. While that is unsettled, the step
//! is reconciled by reconciling that operation (not applied frees the
//! step to run once). Once that took effect, the user may only say it
//! already covers the step (`applied`, which completes the step with that
//! operation as its receipt); saying the step did not take effect would
//! release it to apply the same action a second time, and is refused.

use crate::verification_store::{match_blocker, ActionMatch, OpenIntent, VerificationStore};
use hatch_core::time::Timestamp;
use hatch_core::{Error, Result};
use hatch_policy::step_claims::blocker_state;
use hatch_policy::{
    reconciliation, ActionEffect, ApprovalQueue, Blocker, ClaimStatus, Reconciled, StepClaim,
    StepClaims,
};
use hatch_store::Db;
use hatch_tools::execution::{execution_of_intent, intent_key};

/// One action waiting for a user's account of what it did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsettled {
    /// What to name when reconciling it: an approval id or an execution id.
    pub subject: String,
    /// Who carried it out (`chat:<session>`, `plan:<id>`, an approval's origin).
    pub owner: String,
    /// How far it got, in words.
    pub state: String,
    /// What it was: the tool and arguments, the plan step, the approval title.
    pub detail: String,
    pub since: String,
    /// The arguments `hatch approvals settle <subject>` takes for it;
    /// `None` when it cannot be settled as it stands.
    pub answer: Option<&'static str>,
}

const EITHER: &str = "applied|not-applied";
/// Still shown as running: first say its process is gone.
const INTERRUPTED: &str = "--interrupted applied|not-applied";

/// Replanning can carry the blocker forward to guard against replay.
/// Only the current definition of the step can authorize coverage.
fn current_step_match(db: &Db, claim: &StepClaim) -> Result<ActionMatch> {
    let Some(id) = claim.scope.strip_prefix("plan:") else {
        return Ok(ActionMatch::Different);
    };
    let Some(plan) = crate::PlanStore::new(db).get(id)? else {
        return Ok(ActionMatch::Different);
    };
    if plan.version as i64 != claim.version {
        return Ok(ActionMatch::Different);
    }
    let Some(step) = plan.steps.iter().find(|s| s.id == claim.step_id) else {
        return Ok(ActionMatch::Different);
    };
    match_blocker(db, &claim.blocked_by, step)
}

/// Every action waiting for reconciliation, whichever entry point carried
/// it out: uncertain approvals, direct intents still open, and plan steps
/// carried out directly whose execution did not settle.
pub fn unsettled(db: &Db) -> Result<Vec<Unsettled>> {
    let mut out = Vec::new();
    let q = ApprovalQueue::new(db);
    for a in q.list(None)? {
        if hatch_policy::action_effect(db, &a)? == ActionEffect::Uncertain {
            out.push(Unsettled {
                subject: a.id.clone(),
                owner: a.origin.clone(),
                state: format!("审批已尝试、结果未知（{}）", a.status.as_str()),
                detail: a.title.clone(),
                since: hatch_core::time::to_rfc3339(&a.decided_at.unwrap_or(a.created_at)),
                answer: Some(EITHER),
            });
        }
    }
    let open = VerificationStore::new(db).open_direct(None)?;
    let mut blocked = Vec::new();
    for (claim, state) in StepClaims::new(db).blocked_steps()? {
        match current_step_match(db, &claim)? {
            ActionMatch::Same => blocked.push((claim, state)),
            ActionMatch::Different => {}
            ActionMatch::Unknown => out.push(Unsettled {
                subject: claim.execution_id,
                owner: claim.owner,
                state: "未执行：原操作记录缺失或损坏，无法核对步骤。请恢复原始证据，禁止重试或直接核销".into(),
                detail: format!("{} v{} 步骤 {}，原操作 {}", claim.scope, claim.version, claim.step_id, claim.blocked_by),
                since: String::new(),
                answer: None,
            }),
        }
    }
    for o in &open {
        let contract: serde_json::Value = serde_json::from_str(&o.contract).unwrap_or_default();
        let tool = contract.get("tool").and_then(|t| t.as_str()).unwrap_or("?");
        let args = contract
            .get("arguments")
            .map(|a| a.to_string())
            .unwrap_or_default();
        // Plan steps that were refused because of this action wait on
        // it: they are settled with it, not on their own.
        let waiting: Vec<String> = blocked
            .iter()
            .filter(|(c, _)| c.blocked_by == o.key)
            .map(|(c, _)| format!("{} 步骤 {}", c.scope, c.step_id))
            .collect();
        let waiting = if waiting.is_empty() {
            String::new()
        } else {
            format!("（{} 未执行，随本操作对账）", waiting.join("、"))
        };
        out.push(Unsettled {
            subject: execution_of_intent(&o.key).unwrap_or(&o.key).to_string(),
            owner: o.owner.clone(),
            state: if o.phase == "dispatching" {
                "执行中或进程已中断".into()
            } else {
                "结果未知".into()
            },
            detail: format!("{tool} {args}{waiting}"),
            since: o.recorded_at.clone(),
            answer: Some(if o.phase == "dispatching" { INTERRUPTED } else { EITHER }),
        });
    }
    // A step blocked by an action that took effect: nothing ran for it,
    // and only the user can say whether that action already covers it.
    for (c, state) in &blocked {
        if *state != Blocker::Applied {
            continue;
        }
        let named = execution_of_intent(&c.blocked_by).unwrap_or(&c.blocked_by);
        out.push(Unsettled {
            subject: c.execution_id.clone(),
            owner: c.owner.clone(),
            state: format!("未执行：同一操作 {named} 已在本步骤之外生效，需确认它是否已完成本步骤（只能记为 applied）"),
            detail: format!("{} v{} 步骤 {}", c.scope, c.version, c.step_id),
            since: String::new(),
            answer: Some("applied"),
        });
    }
    for c in StepClaims::new(db).unsettled()? {
        if open.iter().any(|o| o.key == intent_key(&c.execution_id)) {
            continue;
        }
        out.push(Unsettled {
            subject: c.execution_id.clone(),
            owner: c.owner.clone(),
            state: match c.status {
                ClaimStatus::Unknown => "结果未知".into(),
                ClaimStatus::Awaiting => format!("审批记录 {} 缺失，结果未知", c.approval_id),
                _ => "执行中或进程已中断".into(),
            },
            detail: format!("{} v{} 步骤 {}", c.scope, c.version, c.step_id),
            since: String::new(),
            answer: Some(match c.status {
                ClaimStatus::Unknown | ClaimStatus::Awaiting => EITHER,
                _ => INTERRUPTED,
            }),
        });
    }
    Ok(out)
}

/// What a name given to reconcile refers to.
enum Subject {
    Approval(String),
    Execution {
        execution: String,
        intent: Option<OpenIntent>,
        claim: Option<Box<StepClaim>>,
    },
}

fn approval_exists(db: &Db, id: &str) -> Result<bool> {
    match ApprovalQueue::new(db).get(id) {
        Ok(_) => Ok(true),
        Err(Error::NotFound(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// What `key` names, with every record it left read (its approval, its
/// step claim, its open intents) and checked against `owner` before
/// anything is settled: an owner given that did not carry out every one of
/// them is refused. Settling part of an action under the wrong name would
/// release its plan step while another conversation's intent stays held,
/// or settle another conversation's action.
fn resolve(db: &Db, key: &str, owner: Option<&str>) -> Result<Subject> {
    if approval_exists(db, key)? {
        approval_owned_by(db, key, owner)?;
        return Ok(Subject::Approval(key.to_string()));
    }
    let execution = execution_of_intent(key).unwrap_or(key).to_string();
    let claim = StepClaims::new(db).by_execution(&execution)?;
    if let (Some(o), Some(c)) = (owner, &claim) {
        if c.owner != o {
            return Err(owner_mismatch(key, &c.owner, o));
        }
    }
    // A step carried out through an approval is reconciled on the approval.
    if let Some(c) = &claim {
        if !c.approval_id.is_empty() && approval_exists(db, &c.approval_id)? {
            approval_owned_by(db, &c.approval_id, owner)?;
            return Ok(Subject::Approval(c.approval_id.clone()));
        }
    }
    // Every open intent recorded under this execution, whoever owns it:
    // the owner given selects among them, and must be one of them.
    let ikey = intent_key(&execution);
    let all: Vec<OpenIntent> = VerificationStore::new(db)
        .open_direct(None)?
        .into_iter()
        .filter(|o| o.key == ikey)
        .collect();
    let mut intents: Vec<OpenIntent> = match owner {
        Some(o) => {
            let (mine, others): (Vec<_>, Vec<_>) = all.into_iter().partition(|i| i.owner == o);
            if mine.is_empty() {
                if let Some(other) = others.first() {
                    return Err(owner_mismatch(key, &other.owner, o));
                }
            }
            mine
        }
        None => all,
    };
    if intents.len() > 1 {
        return Err(Error::Invalid(format!(
            "{key} belongs to several conversations; name the owner"
        )));
    }
    Ok(Subject::Execution {
        execution,
        intent: intents.pop(),
        claim: claim.map(Box::new),
    })
}

/// Refuse an owner given for approval `id` that did not propose it. An
/// approval's origin is its owner (`chat:<session>`), or starts with it
/// (`plan:<id>:v<n>` for `plan:<id>`).
fn approval_owned_by(db: &Db, id: &str, owner: Option<&str>) -> Result<()> {
    let Some(o) = owner else {
        return Ok(());
    };
    let origin = ApprovalQueue::new(db).get(id)?.origin;
    let owned = origin == o
        || origin
            .strip_prefix(o)
            .is_some_and(|rest| rest.starts_with(':'));
    if owned {
        Ok(())
    } else {
        Err(owner_mismatch(id, &origin, o))
    }
}

fn owner_mismatch(key: &str, actual: &str, given: &str) -> Error {
    Error::Invalid(format!(
        "{key} was carried out by {actual}, not {given}; nothing was changed"
    ))
}

/// Settle the action named `key` with the user's account: `applied` keeps
/// it (done, under its own identity, verified by readback where that
/// applies); otherwise nothing took effect and the same action may be
/// carried out again. Returns the subject it settled and whether this
/// call settled it or found the same decision already made.
pub fn reconcile(
    db: &Db,
    key: &str,
    owner: Option<&str>,
    applied: bool,
    note: &str,
    now: &Timestamp,
) -> Result<(String, Reconciled)> {
    // What `key` names is read in the same transaction that settles it.
    db.transaction(|_| reconcile_in(db, key, owner, applied, note, now))
}

fn reconcile_in(
    db: &Db,
    key: &str,
    owner: Option<&str>,
    applied: bool,
    note: &str,
    now: &Timestamp,
) -> Result<(String, Reconciled)> {
    match resolve(db, key, owner)? {
        Subject::Approval(id) => {
            let claim = StepClaims::new(db).for_approval(&id)?;
            let done = ApprovalQueue::new(db).reconcile(&id, applied, note, now)?;
            // Repeated on a decision already made, too: whatever an
            // earlier, partial settlement left referring to the approval
            // is released (each part only touches records that still do).
            if !applied {
                release_plan_step(db, &id, claim.as_ref(), now)?;
            }
            Ok((id, done))
        }
        Subject::Execution {
            claim: Some(claim),
            ..
        } if claim.status == ClaimStatus::Blocked => {
            let done = settle_blocked(db, key, &claim, applied, note, now)?;
            Ok((claim.execution_id, done))
        }
        Subject::Execution {
            execution,
            intent,
            claim,
        } => {
            // A direct action keeps the note as its output (see
            // `VerificationStore::settle_open`), so it is never empty.
            let note = if note.is_empty() {
                format!("用户对账：{}", if applied { "已生效" } else { "未生效" })
            } else {
                note.to_string()
            };
            let done = settle_execution(
                db,
                key,
                &execution,
                intent.as_ref(),
                claim.as_deref(),
                applied,
                &note,
                now,
            )?;
            Ok((execution, done))
        }
    }
}

/// Settle every record a direct execution left, in the caller's
/// transaction. The first account requires each record to be waiting for
/// one (an intent ended `unknown`, a claim `unknown`) and every update to
/// land, or nothing is written. The same account again settles what an
/// earlier, partial settlement left open and reports `AlreadySettled`
/// only when nothing was left.
#[allow(clippy::too_many_arguments)]
fn settle_execution(
    db: &Db,
    key: &str,
    execution: &str,
    intent: Option<&OpenIntent>,
    claim: Option<&StepClaim>,
    applied: bool,
    note: &str,
    now: &Timestamp,
) -> Result<Reconciled> {
    let c = db.conn();
    let running = intent.is_some_and(|i| i.phase != "unknown")
        || claim.is_some_and(|h| h.status == ClaimStatus::Claimed);
    let repeat = match reconciliation::decision(&c, execution)? {
        // The opposite account: refused.
        Some(prior) if prior != applied => {
            return Err(Error::Invalid(format!(
                "{execution} was already reconciled as {}; a conflicting account is refused",
                reconciliation::words(prior)
            )));
        }
        Some(_) => true,
        None => {
            if intent.is_none() && claim.is_none() {
                return Err(Error::NotFound(format!(
                    "no action {key} is waiting for reconciliation"
                )));
            }
            if claim.is_some_and(|h| !matches!(h.status, ClaimStatus::Unknown | ClaimStatus::Claimed)) {
                return Err(Error::Invalid(format!(
                    "{key} holds a plan step that is not waiting for an account; nothing was changed"
                )));
            }
            false
        }
    };
    if running {
        return Err(Error::Invalid(format!(
            "{key} is still recorded as running: if its process is gone, declare it interrupted first"
        )));
    }
    drop(c);
    let mut changed = false;
    if let Some(i) = intent {
        if !VerificationStore::new(db).settle_open(&i.owner, &i.key, applied, note, now)? {
            return Err(Error::Invalid(format!(
                "the intent record of {key} changed meanwhile; nothing was settled"
            )));
        }
        changed = true;
    }
    if claim.is_some_and(|h| h.status == ClaimStatus::Unknown) {
        if !StepClaims::new(db).reconciled(execution, applied, now)? {
            return Err(Error::Invalid(format!(
                "the plan step held by {key} changed meanwhile; nothing was settled"
            )));
        }
        changed = true;
        if !applied {
            reopen_plan_step(db, claim)?;
        }
    }
    if repeat && !changed {
        return Ok(Reconciled::AlreadySettled);
    }
    if !repeat {
        reconciliation::record(&db.conn(), execution, applied, note, now)?;
    }
    let who = intent
        .map(|i| i.owner.clone())
        .or_else(|| claim.map(|h| h.owner.clone()))
        .unwrap_or_default();
    db.audit(
        &who,
        "direct_action_settled",
        &format!(
            "{execution} {}{}",
            if applied { "applied" } else { "not_applied" },
            if repeat { " (completing an earlier settlement)" } else { "" }
        ),
    )?;
    Ok(if repeat {
        Reconciled::AlreadySettled
    } else {
        Reconciled::Settled
    })
}

/// Settle a step blocked by another operation (see the module docs): it
/// follows that operation, and only "it already covers the step" is an
/// account of it, once that operation took effect.
fn settle_blocked(
    db: &Db,
    key: &str,
    claim: &StepClaim,
    applied: bool,
    note: &str,
    now: &Timestamp,
) -> Result<Reconciled> {
    if current_step_match(db, claim)? != ActionMatch::Same {
        return Err(Error::Invalid(format!(
            "{key} cannot cover this plan step: the original action does not match its current definition"
        )));
    }
    let execution = claim.execution_id.as_str();
    let operation = claim.blocked_by.as_str();
    let named = execution_of_intent(operation).unwrap_or(operation);
    let state = blocker_state(&db.conn(), operation)?;
    match state {
        Blocker::Unsettled => Err(Error::Invalid(format!(
            "{key} was never carried out: it was refused because the identical action {named} may already have taken effect. Reconcile {named} instead; this step follows it (not applied frees the step to run once). Nothing was changed"
        ))),
        Blocker::Gone => Err(Error::Invalid(format!(
            "{key} was never carried out, and the identical action it waited on ({named}) did not take effect: the step is free to be carried out, so there is nothing to reconcile"
        ))),
        Blocker::Applied if !applied => Err(Error::Invalid(format!(
            "{key} was never carried out, but the identical action {named} took effect: releasing this step would apply it a second time, so it is not released. Say `applied` if {named} already did what the step asks; if it really has to be done again, revise the plan. Nothing was changed"
        ))),
        Blocker::Applied => {
            if !StepClaims::new(db).covered(execution, now)? {
                return Err(Error::Invalid(format!(
                    "the plan step held by {key} changed meanwhile; nothing was settled"
                )));
            }
            let note = if note.is_empty() {
                format!("用户确认：已由 {named} 完成")
            } else {
                note.to_string()
            };
            reconciliation::record(&db.conn(), execution, true, &note, now)?;
            db.audit(
                &claim.owner,
                "blocked_step_covered",
                &format!("{execution} covered by {named}"),
            )?;
            Ok(Reconciled::Settled)
        }
    }
}

/// The user declares that the process carrying out the action named `key`
/// is gone before it reported: its intent record and the plan step it
/// holds now have an unknown outcome, to be reconciled. A running action
/// is never reconciled directly, since its real receipt may still arrive;
/// this is the user's word that it will not. Approvals are never running
/// in this sense: an error.
pub fn interrupted(db: &Db, key: &str, owner: Option<&str>, now: &Timestamp) -> Result<String> {
    db.transaction(|_| interrupted_in(db, key, owner, now))
}

fn interrupted_in(db: &Db, key: &str, owner: Option<&str>, now: &Timestamp) -> Result<String> {
    let Subject::Execution {
        execution,
        intent,
        claim,
    } = resolve(db, key, owner)?
    else {
        return Err(Error::Invalid(format!(
            "{key} is an approval: say whether it took effect instead"
        )));
    };
    db.transaction(|_| {
        let by_intent = match &intent {
            Some(i) => VerificationStore::new(db).interrupted(&i.owner, &i.key, now)?,
            None => false,
        };
        let by_claim = StepClaims::new(db).interrupted(&execution, now)?;
        if !by_intent && !by_claim {
            return Err(Error::Invalid(format!("{key} is not recorded as running")));
        }
        let who = intent
            .as_ref()
            .map(|i| i.owner.clone())
            .or_else(|| claim.as_ref().map(|c| c.owner.clone()))
            .unwrap_or_default();
        db.audit(
            &who,
            "direct_action_interrupted",
            &format!("{execution} (declared by the user)"),
        )
    })?;
    Ok(execution)
}

/// A plan step whose attempt through approval `approval_id` was
/// reconciled as not applied may be carried out again: the dispatch
/// record waiting on that approval is cleared, and so is the plan step's
/// own reference to it (otherwise a resumed run would wait on the old
/// approval again). Only records that still refer to this approval are
/// touched, so a newer attempt made meanwhile is left alone.
fn release_plan_step(
    db: &Db,
    approval_id: &str,
    claim: Option<&StepClaim>,
    now: &Timestamp,
) -> Result<()> {
    VerificationStore::new(db).reopen_for_approval(approval_id)?;
    crate::PlanStore::new(db).release_approval(approval_id, now)?;
    reopen_plan_step(db, claim)
}

/// A plan step whose attempt was reconciled as not applied may be carried
/// out again: its dispatch record in that plan version is cleared.
fn reopen_plan_step(db: &Db, claim: Option<&StepClaim>) -> Result<()> {
    let Some(c) = claim else {
        return Ok(());
    };
    let Some(plan_id) = c.scope.strip_prefix("plan:") else {
        return Ok(());
    };
    VerificationStore::new(db).reopen(plan_id, c.version, &c.step_id)
}

#[cfg(test)]
#[path = "../tests/unit/reconcile.rs"]
mod tests;
