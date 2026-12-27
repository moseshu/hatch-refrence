//! One turn's plan bookkeeping: the bound plan (snapshot at turn start),
//! the calls made so far, and the stop-on-drift enforcement.
//!
//! Kept apart from [`crate::reanchor`] so that file stays the pure
//! coverage / rendering logic. The agent loop owns one `TurnPlan` per
//! turn (or none, when the turn is unbound).

use crate::reanchor::{
    check_coverage, check_drift, is_anchor_step, is_state_changing, plan_permits,
    render_anchor_with, CallRef, CallStage, Drift, PlanTurnReport,
};
use crate::report::StopReason;
use crate::session::SessionStore;
use crate::unanswered;
use hatch_core::time::Timestamp;
use hatch_core::{Result, Trust};
use hatch_llm::ChatMessage;
use hatch_plan::{Plan, PlanStatus, PlanStore};
use hatch_policy::{ActionEffect, ApprovalQueue};
use hatch_store::Db;

/// A turn bound to a plan. The plan is a snapshot from turn start; a
/// plan that changes mid-turn is re-read next turn.
pub struct TurnPlan {
    plan: Plan,
    every: usize,
    calls: Vec<CallRef>,
    /// The plan's persistent progress at this version: each step some
    /// execution holds, and how far it got (see [`hatch_policy::StepClaims`]).
    progress: Vec<(String, hatch_policy::ClaimStatus)>,
}

/// What a turn's plan setting came to. Only a turn with no plan named
/// runs as plain chat; a named plan that cannot anchor the turn is not
/// the same as no plan.
pub enum PlanBinding {
    /// No plan was named: the turn runs unbound.
    Unbound,
    /// Bound to an approved (or executing) plan.
    Bound(Box<TurnPlan>),
    /// A plan was named but cannot anchor the turn: it is missing, no
    /// longer approved (needs re-approval, blocked, done, …), or could not
    /// be read. Nothing that changes state may run under it.
    Invalid(String),
}

impl PlanBinding {
    /// Bind a turn to the plan it names, if any.
    pub fn resolve(db: &Db, plan_id: Option<&str>, every: usize) -> PlanBinding {
        let Some(plan_id) = plan_id else {
            return PlanBinding::Unbound;
        };
        match PlanStore::new(db).get(plan_id) {
            Ok(Some(plan)) if matches!(plan.status, PlanStatus::Approved | PlanStatus::Executing) => {
                let mut bound = TurnPlan {
                    plan,
                    every: every.max(1),
                    calls: Vec::new(),
                    progress: Vec::new(),
                };
                bound.load_progress(db);
                PlanBinding::Bound(Box::new(bound))
            }
            Ok(Some(plan)) => PlanBinding::Invalid(format!(
                "plan {plan_id} is {}, not approved",
                plan.status.as_str()
            )),
            Ok(None) => PlanBinding::Invalid(format!("plan {plan_id} does not exist")),
            Err(e) => PlanBinding::Invalid(format!("plan {plan_id} could not be read: {e}")),
        }
    }
}

impl TurnPlan {
    /// Bind a turn to a plan. Only `approved` / `executing` plans anchor
    /// a turn; `None` otherwise. See [`PlanBinding`] for what a turn that
    /// named a plan which does not bind must do.
    pub fn bind(db: &Db, plan_id: &str, every: usize) -> Option<TurnPlan> {
        match PlanBinding::resolve(db, Some(plan_id), every) {
            PlanBinding::Bound(p) => Some(*p),
            _ => None,
        }
    }

    pub fn plan_id(&self) -> &str {
        &self.plan.id
    }

    /// The anchor text for this step, or `None` on non-anchor steps.
    pub fn anchor_for_step(&self, step: usize) -> Option<String> {
        if !is_anchor_step(step, self.every) {
            return None;
        }
        Some(render_anchor_with(&self.plan, &self.coverage()))
    }

    /// This turn's coverage with the plan's persistent progress laid
    /// over it: the model and the report see a step another session or a
    /// plan run already carried out as done, not as still to do.
    ///
    /// A state-changing call finishes a step only through the claim its
    /// execution took (see `hatch_policy::StepClaims`): the claim records
    /// which step that one write carried out. Matching the call against
    /// the steps again could credit it to a second step as well (a step
    /// whose empty arguments it fits), so writes are left out of the
    /// matching here and still count for what was off the plan. Calls that
    /// change nothing keep being matched: they hold no claims.
    fn coverage(&self) -> crate::reanchor::Coverage {
        let unclaimed: Vec<CallRef> = self
            .calls
            .iter()
            .filter(|c| !c.class.is_some_and(is_state_changing))
            .cloned()
            .collect();
        let mut cov = check_coverage(&self.plan.steps, &unclaimed);
        cov.off_plan = check_coverage(&self.plan.steps, &self.calls).off_plan;
        crate::reanchor::merge_progress(&mut cov, &self.progress);
        // In plan order, as check_coverage lists them.
        let order = |id: &String| self.plan.steps.iter().position(|s| &s.id == id);
        for list in [
            &mut cov.covered,
            &mut cov.awaiting,
            &mut cov.unsettled,
            &mut cov.uncovered,
        ] {
            list.sort_by_key(order);
        }
        cov
    }

    /// Re-read the plan's persistent progress. Best-effort: unreadable
    /// progress leaves the last one read.
    fn load_progress(&mut self, db: &Db) {
        if let Ok(claims) =
            hatch_policy::StepClaims::new(db).progress(&self.scope(), self.version())
        {
            self.progress = claims
                .into_iter()
                .filter(|c| self.plan.steps.iter().any(|s| s.id == c.step_id))
                .map(|c| (c.step_id, c.status))
                .collect();
        }
    }

    /// Record one call with the stage it reached (blocked-by-skill calls
    /// never ran, so the caller does not record them).
    pub fn note_call(&mut self, call: CallRef) {
        self.calls.push(call);
    }

    /// Bring the calls that went through an approval up to date (see
    /// [`refresh_calls`]). Approvals proposed before the plan's current
    /// version was approved never finish one of its steps: they were not
    /// consented to under this version.
    pub fn refresh(&mut self, db: &Db) {
        let since = self
            .plan
            .decided_at
            .as_deref()
            .and_then(|t| hatch_core::time::parse_rfc3339(t).ok());
        refresh_calls(db, &mut self.calls, since.as_ref());
        // Only an approval bound to this plan's scope may credit a step
        // as Done. An unbound historical receipt keeps its Unknown/Unsettled
        // state (so it is never replayed), but does not mark this step done.
        let scope = self.scope();
        let claims = hatch_policy::StepClaims::new(db);
        for call in &mut self.calls {
            if call.stage != CallStage::Done {
                continue;
            }
            let Some(id) = call.approval_id.as_deref() else {
                continue;
            };
            let owned = claims
                .for_approval(id)
                .ok()
                .flatten()
                .is_some_and(|c| c.scope == scope);
            if !owned {
                call.stage = CallStage::Attempted;
            }
        }
        self.load_progress(db);
    }

    /// The authorization scope of the bound plan, for step claims.
    pub fn scope(&self) -> String {
        hatch_policy::plan_scope(&self.plan.id)
    }

    /// The bound plan's version.
    pub fn version(&self) -> i64 {
        self.plan.version as i64
    }

    /// The steps that authorize this state-changing call, in plan order:
    /// the candidates for its step claim.
    pub fn authorizing_steps(&self, call: &CallRef) -> Vec<String> {
        crate::reanchor::authorizing_steps(&self.plan.steps, call)
    }

    /// Whether `call` may take effect: checked before it runs or is
    /// queued (see [`plan_permits`]).
    pub fn permits(&self, call: &CallRef) -> bool {
        plan_permits(&self.plan.steps, call)
    }

    /// Drift check after a step. `None` means on track.
    pub fn after_step(&self) -> Option<Drift> {
        check_drift(&self.plan.steps, &self.calls, self.every)
    }

    /// Coverage summary for the report / receipt.
    pub fn report(&self, drift: Option<&str>) -> PlanTurnReport {
        let cov = self.coverage();
        PlanTurnReport {
            plan_id: self.plan.id.clone(),
            covered: cov.covered,
            awaiting: cov.awaiting,
            unsettled: cov.unsettled,
            uncovered: cov.uncovered,
            off_plan: cov.off_plan,
            drift: drift.map(|d| d.to_string()),
        }
    }
}

/// Stop a turn on drift: flag the plan `needs_reapproval` through the
/// existing path (a fresh human decision is submitted — nothing here
/// approves anything), tell the user in the transcript, annotate any
/// still-pending approvals, and return the stop reason for the caller
/// to record. The turn stops even if flagging fails — the stop itself
/// is the enforcement; the flag is for the next turn.
pub fn stop_on_drift(
    db: &Db,
    sessions: &SessionStore,
    session: &str,
    approvals: &[String],
    plan_id: &str,
    drift: &Drift,
    now: &Timestamp,
) -> Result<StopReason> {
    let flagged = PlanStore::new(db).flag_deviation(plan_id, &drift.reason, now);
    let note = match &flagged {
        Ok(()) => format!(
            "（已偏离计划，停下等你决定：{}。计划已标记为需重新审批。）",
            drift.reason
        ),
        Err(e) => format!(
            "（已偏离计划，停下等你决定：{}。但标记需重新审批失败（{e}），请检查计划状态。）",
            drift.reason
        ),
    };
    sessions.append(session, &ChatMessage::assistant(&note), Trust::System, now)?;
    unanswered::annotate(db, sessions, session, approvals, now);
    Ok(StopReason::PlanDeviation(drift.reason.clone()))
}

/// Bring each call that went through an approval up to date with what
/// became of that approval since: run (done, unless the run was recorded
/// as having taken no effect), still waiting, needing reconciliation, or
/// gone (rejected, expired, superseded, failed). An approval that is gone
/// no longer holds a step. With `since`, an approval proposed before it
/// finishes nothing. Best-effort: an approval that cannot be read holds
/// nothing. Shared by the turn's own plan check and by evaluations, so
/// both judge a trajectory alike.
pub fn refresh_calls(db: &Db, calls: &mut [CallRef], since: Option<&Timestamp>) {
    let queue = ApprovalQueue::new(db);
    for call in calls {
        let Some(id) = call.approval_id.as_deref() else {
            continue;
        };
        if matches!(call.stage, CallStage::Attempted | CallStage::Discovery) {
            continue;
        }
        let Ok(a) = queue.get(id) else {
            call.stage = CallStage::Attempted;
            continue;
        };
        if since.is_some_and(|t| a.created_at < *t) {
            call.stage = CallStage::Attempted;
            continue;
        }
        // The shared rule (`hatch_policy::effect_of`): an error reply is
        // unsettled, never done; only a refusal before the attempt is
        // "attempted, nothing ran".
        call.stage = match hatch_policy::action_effect(db, &a) {
            Ok(ActionEffect::Waiting) => CallStage::Awaiting,
            Ok(ActionEffect::Applied) => CallStage::Done,
            Ok(ActionEffect::NotRun) => CallStage::Attempted,
            Ok(ActionEffect::Uncertain) | Err(_) => CallStage::Unsettled,
        };
    }
}
