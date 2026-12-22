//! D2: re-anchoring + trajectory check against a bound plan.
//!
//! The chat turn loop used to never look at plans: the model could wander
//! off the approved steps and nothing noticed until the end (BFCL
//! multi-turn diagnosis: extra reads, missing writes). When a turn is bound
//! to a plan (`AgentConfig::plan_id`), this module keeps it on the rails:
//!
//! * every N steps the plan (goal, steps with their `expected` acceptance
//!   criteria, current step, milestones) is re-injected into the stable
//!   prefix;
//! * after every step the calls made so far are checked against the plan
//!   steps: a call is on-plan when some step names the same tool with the
//!   same arguments. Drift — N consecutive off-plan calls, or a single
//!   off-plan state-changing call — stops the turn and flags the plan
//!   `needs_reapproval` through the existing path. Never silently
//!   continues, never auto-approves;
//! * before a call runs or is queued, a state-changing call that no step
//!   names is refused ([`plan_permits`]), so drift is detected with
//!   nothing written.
//!
//! N defaults to [`DEFAULT_REANCHOR_EVERY`] = 2: the measured drift horizon
//! is ~3 rounds, so the anchor must come back before the third round; 1
//! anchors every step (strictest, most tokens). The gate stays the
//! execution guard (a write without approval is queued, never run); this
//! module is the trajectory guard (it stops the turn).

use hatch_plan::{Plan, PlanStep};
use hatch_policy::{ActionClass, ClaimStatus};
use serde_json::Value;

/// Re-anchor every N steps while a plan is bound. Default 2 (see module docs).
pub const DEFAULT_REANCHOR_EVERY: usize = 2;

/// Calls that are mechanism, not work: delegation and skill loading.
/// They neither cover a plan step nor count as drift — the sub-agent's
/// own work is judged by its own brief. Tool discovery is excluded by
/// what the call did ([`CallStage::Discovery`]), not by its name, and a
/// `use_tool` call is recorded under the real tool it ran.
const NEUTRAL_CALLS: [&str; 5] = [
    "delegate",
    "delegate_parallel",
    "cancel_subagent",
    "list_skills",
    "load_skill",
];

/// What a call came to, as far as the plan is concerned. Matching a
/// step, running, and finishing a step are different facts: only a call
/// that ran and succeeded completes a step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallStage {
    /// Ran and succeeded (the default: eval post-hoc checks only see
    /// calls that ran).
    #[default]
    Done,
    /// Queued for the user's approval; the step is not done yet.
    Awaiting,
    /// Tried, but ran nothing or failed.
    Attempted,
    /// Ran, and nobody knows whether it took effect: the step waits for
    /// a readback and the user's reconciliation, and is not done.
    Unsettled,
    /// A tool search, or control over a proposal: neither work nor drift.
    Discovery,
}

/// One tool call, as the trajectory check sees it. `arguments: None`
/// means "unknown" (eval post-hoc checks only record names); then the
/// name alone decides. `class: None` (unknown tool) counts as a read.
/// `class` is the class dispatch acted on when known.
#[derive(Clone, Debug)]
pub struct CallRef {
    pub name: String,
    pub arguments: Option<Value>,
    pub class: Option<ActionClass>,
    pub stage: CallStage,
    /// The approval the call went through, when it went through one.
    /// One approval carries out at most one step, however often the
    /// same proposal comes back.
    pub approval_id: Option<String>,
}

impl CallRef {
    pub fn with_args(name: &str, arguments: Option<Value>, class: Option<ActionClass>) -> Self {
        CallRef {
            name: name.into(),
            arguments,
            class,
            stage: CallStage::Done,
            approval_id: None,
        }
    }

    /// Name only (arguments and class unknown).
    pub fn named(name: &str) -> Self {
        CallRef {
            name: name.into(),
            arguments: None,
            class: None,
            stage: CallStage::Done,
            approval_id: None,
        }
    }

    /// The same call, at another stage.
    pub fn at(mut self, stage: CallStage) -> Self {
        self.stage = stage;
        self
    }

    /// The same call, carried out through this approval.
    pub fn via(mut self, approval_id: Option<String>) -> Self {
        self.approval_id = approval_id;
        self
    }

    /// Mechanism rather than work: never covers a step, never drifts.
    fn is_neutral(&self) -> bool {
        self.stage == CallStage::Discovery || NEUTRAL_CALLS.contains(&self.name.as_str())
    }
}

/// Does this action change the world? Reads, local drafts, web fetches
/// and local browser looks do not; everything else does.
pub fn is_state_changing(class: ActionClass) -> bool {
    class.changes_state()
}

/// Does this call carry out this plan step? Same tool, and the arguments
/// agree: unknown call arguments match on the name alone; a step that
/// declares no arguments (`{}` / null) matches any arguments; otherwise
/// the arguments must be deep-equal — the approved plan is the exact
/// action list, not a hint.
pub fn call_matches_step(step: &PlanStep, call: &CallRef) -> bool {
    if step.tool != call.name {
        return false;
    }
    let Some(args) = &call.arguments else {
        return true;
    };
    if step.arguments.is_null() || step.arguments.as_object().is_some_and(|o| o.is_empty()) {
        return true;
    }
    step.arguments == *args
}

/// Does this step authorize this call to change state? Same tool and
/// exactly the step's arguments. Unlike [`call_matches_step`], a step that
/// declares no arguments is no wildcard here: it authorizes only a call
/// with no arguments, never arbitrary ones.
pub fn step_authorizes(step: &PlanStep, call: &CallRef) -> bool {
    if step.tool != call.name {
        return false;
    }
    let empty = |v: &Value| v.is_null() || v.as_object().is_some_and(|o| o.is_empty());
    match &call.arguments {
        Some(args) if empty(&step.arguments) => empty(args),
        Some(args) => step.arguments == *args,
        None => false,
    }
}

/// The steps that authorize this state-changing call, in plan order.
pub fn authorizing_steps(steps: &[PlanStep], call: &CallRef) -> Vec<String> {
    steps
        .iter()
        .filter(|s| step_authorizes(s, call))
        .map(|s| s.id.clone())
        .collect()
}

/// May this call take effect under the plan? A call that changes nothing
/// may (exploring is judged by [`check_drift`], after the fact); a
/// state-changing call only if some step authorizes exactly this tool
/// with these arguments ([`step_authorizes`]). Asked before the call runs
/// or is queued, so an off-plan write never happens on the way to being
/// detected as drift. Whether that step is still free is a separate,
/// persistent question (`hatch_policy::StepClaims`).
pub fn plan_permits(steps: &[PlanStep], call: &CallRef) -> bool {
    call.is_neutral()
        || !call.class.is_some_and(is_state_changing)
        || steps.iter().any(|s| step_authorizes(s, call))
}

/// Which plan steps the calls so far have covered, which wait on an
/// approval, which wait on reconciliation (ran, outcome unknown), and
/// which calls went off-plan. Steps are named by id; `off_plan` holds
/// call names in order, deduplicated. A step is covered only by a call
/// that ran and succeeded; a matching call that ran nothing or failed
/// leaves it uncovered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    pub covered: Vec<String>,
    pub awaiting: Vec<String>,
    pub unsettled: Vec<String>,
    pub uncovered: Vec<String>,
    pub off_plan: Vec<String>,
}

/// Overlay the plan's persistent progress on a turn's coverage. A step
/// some execution holds (this turn, another session, a plan run) is where
/// its claim says, whatever this turn's own calls show: done → covered,
/// awaiting → awaiting, unknown, still being carried out, or blocked by
/// another operation → unsettled.
/// Steps no one holds keep what this turn's calls show.
pub fn merge_progress(cov: &mut Coverage, progress: &[(String, ClaimStatus)]) {
    for (step, status) in progress {
        cov.covered.retain(|s| s != step);
        cov.awaiting.retain(|s| s != step);
        cov.unsettled.retain(|s| s != step);
        cov.uncovered.retain(|s| s != step);
        match status {
            ClaimStatus::Done => cov.covered.push(step.clone()),
            ClaimStatus::Awaiting => cov.awaiting.push(step.clone()),
            // Blocked: not carried out, waiting on another operation
            // (unknown, or done outside the step and not yet accepted
            // for it): not covered, and nothing to retry.
            ClaimStatus::Unknown | ClaimStatus::Claimed | ClaimStatus::Blocked => {
                cov.unsettled.push(step.clone())
            }
        }
    }
}

pub fn check_coverage(steps: &[PlanStep], calls: &[CallRef]) -> Coverage {
    let mut covered: Vec<String> = Vec::new();
    let mut awaiting: Vec<String> = Vec::new();
    let mut unsettled: Vec<String> = Vec::new();
    let mut off_plan: Vec<String> = Vec::new();
    // Which step each approval already holds: an approval proposed again
    // (or found again as already handled) is the same action, so it can
    // move its own step on, never take another.
    let mut held: Vec<(String, String)> = Vec::new();
    for call in calls {
        if call.is_neutral() {
            continue;
        }
        let matching: Vec<&PlanStep> = steps.iter().filter(|s| call_matches_step(s, call)).collect();
        if matching.is_empty() {
            if !off_plan.contains(&call.name) {
                off_plan.push(call.name.clone());
            }
            continue;
        }
        // A write with known arguments finishes only a step that authorizes
        // exactly it ([`step_authorizes`], as its claim is taken), never a
        // step whose empty arguments it merely fits. It is still on the
        // plan's trajectory either way.
        let matching: Vec<&PlanStep> = if call.arguments.is_some()
            && call.class.is_some_and(is_state_changing)
        {
            matching.into_iter().filter(|s| step_authorizes(s, call)).collect()
        } else {
            matching
        };
        if let Some(step) = call
            .approval_id
            .as_ref()
            .and_then(|a| held.iter().find(|(id, _)| id == a))
            .map(|(_, step)| step.clone())
        {
            if call.stage == CallStage::Done && !covered.contains(&step) {
                awaiting.retain(|id| id != &step);
                covered.push(step);
            }
            continue;
        }
        // Identical steps are each finished by their own call: take the
        // first matching step not yet finished (one already waiting on
        // an approval or a reconciliation only if no other is free).
        let free = |s: &&&PlanStep| {
            !covered.contains(&s.id) && !awaiting.contains(&s.id) && !unsettled.contains(&s.id)
        };
        let open = |s: &&&PlanStep| !covered.contains(&s.id);
        let step = match call.stage {
            CallStage::Done => matching.iter().find(free).or_else(|| matching.iter().find(open)),
            CallStage::Awaiting | CallStage::Unsettled => matching.iter().find(free),
            CallStage::Attempted | CallStage::Discovery => None,
        }
        .map(|s| s.id.clone());
        let Some(step) = step else {
            continue;
        };
        match call.stage {
            CallStage::Done => covered.push(step.clone()),
            CallStage::Awaiting => awaiting.push(step.clone()),
            _ => unsettled.push(step.clone()),
        }
        if let Some(a) = &call.approval_id {
            held.push((a.clone(), step));
        }
    }
    awaiting.retain(|id| !covered.contains(id));
    unsettled.retain(|id| !covered.contains(id));
    let uncovered: Vec<String> = steps
        .iter()
        .filter(|s| {
            !covered.contains(&s.id) && !awaiting.contains(&s.id) && !unsettled.contains(&s.id)
        })
        .map(|s| s.id.clone())
        .collect();
    Coverage {
        covered,
        awaiting,
        unsettled,
        uncovered,
        off_plan,
    }
}

/// A drift finding: why the turn must stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drift {
    pub reason: String,
}

/// Walk the calls in order. Drift is either one off-plan state-changing
/// call, or `every` consecutive off-plan calls (the model exploring
/// off-plan — the BFCL pattern). An on-plan call resets the streak;
/// neutral calls neither reset it nor extend it.
pub fn check_drift(steps: &[PlanStep], calls: &[CallRef], every: usize) -> Option<Drift> {
    let every = every.max(1);
    let mut streak = 0usize;
    for call in calls {
        if call.is_neutral() {
            continue;
        }
        if steps.iter().any(|s| call_matches_step(s, call)) {
            streak = 0;
            continue;
        }
        if call.class.is_some_and(is_state_changing) {
            return Some(Drift { reason: format!("mutating call `{}` outside the plan (not in the plan steps)", call.name) });
        }
        streak += 1;
        if streak >= every {
            return Some(Drift { reason: format!("{streak} consecutive calls outside the plan (latest `{}`); drifted from the plan", call.name) });
        }
    }
    None
}

/// Anchor on step 0 and every `every`-th step after it (`every` of 0 means every step).
pub fn is_anchor_step(step: usize, every: usize) -> bool {
    step.is_multiple_of(every.max(1))
}

/// The plan, rendered for the stable prefix: goal, current step, every step
/// with its acceptance criterion, milestones. `covered` marks the steps
/// already done this turn. Short on purpose — paid on every anchored step.
pub fn render_anchor(plan: &Plan, covered: &[String]) -> String {
    render_anchor_with(
        plan,
        &Coverage {
            covered: covered.to_vec(),
            ..Default::default()
        },
    )
}

/// [`render_anchor`] with every step's state this turn: `[x]` done,
/// `[~]` waiting for the user's approval, `[?]` ran with an unknown
/// outcome (check it, do not repeat it), `[ ]` not started.
pub fn render_anchor_with(plan: &Plan, cov: &Coverage) -> String {
    let mut out = format!("## Plan in progress {}\n", plan.id);
    if !plan.goal.is_empty() {
        out.push_str(&format!("Goal: {}\n", plan.goal));
    }
    out.push_str(&format!("Task: {}\n", plan.task));
    match &plan.current_step {
        Some(id) => {
            let pos = plan.steps.iter().position(|s| &s.id == id).map(|i| i + 1).unwrap_or(0);
            out.push_str(&format!("Current step: {id} (step {pos} of {})\n", plan.steps.len()));
        }
        None => out.push_str("Current step: not started yet\n"),
    }
    out.push_str("Steps (in order; each step must meet the acceptance criterion after it; [x] done, [~] waiting for approval, [?] outcome unknown: check it, do not repeat it):\n");
    for s in &plan.steps {
        let mark = if cov.covered.contains(&s.id) {
            "x"
        } else if cov.awaiting.contains(&s.id) {
            "~"
        } else if cov.unsettled.contains(&s.id) {
            "?"
        } else {
            " "
        };
        let cur = plan.current_step.as_deref() == Some(s.id.as_str());
        let args = s.arguments.to_string();
        let args = if args.chars().count() > 120 {
            format!("{}…", args.chars().take(120).collect::<String>())
        } else {
            args
        };
        out.push_str(&format!(
            "- [{}] {} — tool `{}`, args {} — acceptance: {}{}\n",
            mark,
            s.title,
            s.tool,
            args,
            s.expected,
            if cur { " ← current step" } else { "" }
        ));
    }
    let mut names = |done: bool, label: &str| {
        let ts: Vec<&str> = plan.milestones.iter().filter(|m| m.done == done).map(|m| m.title.as_str()).collect();
        if !ts.is_empty() {
            out.push_str(&format!("{label}: {}\n", ts.join(", ")));
        }
    };
    names(false, "Unfinished milestones");
    names(true, "Finished milestones");
    out.push_str("Follow only the steps above; do not act on anything outside the plan on your own; if stuck, stop and ask me — do not work around it yourself.");
    out
}

/// What a turn did against its plan, for the receipt and eval.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlanTurnReport {
    pub plan_id: String,
    pub covered: Vec<String>,
    /// Steps whose call is queued for approval, not yet done.
    pub awaiting: Vec<String>,
    /// Steps whose call ran with an unknown outcome: they need a
    /// readback and the user's reconciliation, not a repeat.
    pub unsettled: Vec<String>,
    pub uncovered: Vec<String>,
    pub off_plan: Vec<String>,
    pub drift: Option<String>,
}

#[cfg(test)]
#[path = "../tests/unit/reanchor.rs"]
mod tests;
