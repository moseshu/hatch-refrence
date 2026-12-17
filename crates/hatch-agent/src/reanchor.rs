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
//!   continues, never auto-approves.
//!
//! N defaults to [`DEFAULT_REANCHOR_EVERY`] = 2: the measured drift horizon
//! is ~3 rounds, so the anchor must come back before the third round; 1
//! anchors every step (strictest, most tokens). The gate stays the
//! execution guard (a write without approval is queued, never run); this
//! module is the trajectory guard (it stops the turn).

use hatch_plan::{Plan, PlanStep};
use hatch_policy::ActionClass;
use serde_json::Value;

/// Re-anchor every N steps while a plan is bound. Default 2 (see module docs).
pub const DEFAULT_REANCHOR_EVERY: usize = 2;

/// Calls that are mechanism, not work: delegation, skill loading and the
/// tool bridge's own lookup. They neither cover a plan step nor count as
/// drift — the sub-agent's own work is judged by its own brief, and a
/// `find_tool` / `use_tool` call is recorded under the real tool it ran.
const NEUTRAL_CALLS: [&str; 5] = [
    "delegate",
    "delegate_parallel",
    "cancel_subagent",
    "list_skills",
    "load_skill",
];

/// One executed tool call, as the trajectory check sees it. `arguments:
/// None` means "unknown" (eval post-hoc checks only record names); then
/// the name alone decides. `class: None` (unknown tool) counts as a read.
#[derive(Clone, Debug)]
pub struct CallRef {
    pub name: String,
    pub arguments: Option<Value>,
    pub class: Option<ActionClass>,
}

impl CallRef {
    pub fn with_args(name: &str, arguments: Option<Value>, class: Option<ActionClass>) -> Self {
        CallRef {
            name: name.into(),
            arguments,
            class,
        }
    }

    /// Name only (arguments and class unknown).
    pub fn named(name: &str) -> Self {
        CallRef {
            name: name.into(),
            arguments: None,
            class: None,
        }
    }
}

/// Does this action change the world? Reads, local drafts, web fetches
/// and local browser looks do not; everything else does.
pub fn is_state_changing(class: ActionClass) -> bool {
    !matches!(
        class,
        ActionClass::ReadPersonal
            | ActionClass::DraftMessage
            | ActionClass::FetchWeb
            | ActionClass::BrowseLocal
    )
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

/// Which plan steps the calls so far have covered, and which calls went
/// off-plan. Steps are named by id; `off_plan` holds call names in order, deduplicated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    pub covered: Vec<String>,
    pub uncovered: Vec<String>,
    pub off_plan: Vec<String>,
}

pub fn check_coverage(steps: &[PlanStep], calls: &[CallRef]) -> Coverage {
    let mut covered: Vec<String> = Vec::new();
    let mut off_plan: Vec<String> = Vec::new();
    for call in calls {
        if NEUTRAL_CALLS.contains(&call.name.as_str()) {
            continue;
        }
        match steps.iter().find(|s| call_matches_step(s, call)) {
            Some(s) => {
                if !covered.contains(&s.id) {
                    covered.push(s.id.clone());
                }
            }
            None => {
                if !off_plan.contains(&call.name) {
                    off_plan.push(call.name.clone());
                }
            }
        }
    }
    let uncovered: Vec<String> = steps.iter().filter(|s| !covered.contains(&s.id)).map(|s| s.id.clone()).collect();
    Coverage {
        covered,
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
        if NEUTRAL_CALLS.contains(&call.name.as_str()) {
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
    out.push_str("Steps (in order; each step must meet the acceptance criterion after it):\n");
    for s in &plan.steps {
        let done = covered.contains(&s.id);
        let cur = plan.current_step.as_deref() == Some(s.id.as_str());
        let args = s.arguments.to_string();
        let args = if args.chars().count() > 120 {
            format!("{}…", args.chars().take(120).collect::<String>())
        } else {
            args
        };
        out.push_str(&format!(
            "- [{}] {} — tool `{}`, args {} — acceptance: {}{}\n",
            if done { "x" } else { " " },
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
    pub uncovered: Vec<String>,
    pub off_plan: Vec<String>,
    pub drift: Option<String>,
}

#[cfg(test)]
#[path = "../tests/unit/reanchor.rs"]
mod tests;
