//! Agent configuration: per-agent settings and per-turn knobs.
//!
//! Split out of `agent.rs` so the turn-loop file stays under the
//! 400-line limit. Moved verbatim; behaviour is unchanged.

use crate::progress::Observer;
use crate::subagent::Delegation;
use chrono_tz::Tz;
use hatch_core::{CancelToken, Trust};
use hatch_llm::{StreamSink, ToolCall, Workload};
use hatch_store::Db;
use hatch_plan::acceptance::AcceptanceItem;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub user_name: String,
    pub user_email: String,
    pub tz: Tz,
    pub max_steps: usize,
    /// Treat each ask_user invocation as a new question in a scripted reply sequence.
    pub repeat_ask_user: bool,
    /// §3.4: total context budget in (estimated) tokens — a quality /
    /// cost choice, not a window. Default [`crate::context_budget::DEFAULT_TOTAL_BUDGET`].
    pub total_budget: usize,
    /// §3.4: fraction of the declared context window that also caps
    /// the total (`effective = min(total_budget, window × ratio)`).
    /// Default [`crate::context_budget::DEFAULT_WINDOW_RATIO`].
    pub window_ratio: f64,
    /// §3.4: the running model's declared context window in tokens
    /// (static configuration, OMB #23). `None` = unknown: the absolute
    /// total is the only cap.
    pub context_window: Option<usize>,
    pub keep_tail_turns: usize,
    pub max_tokens: Option<u32>,
    /// Model workload for this agent's calls.
    pub workload: Workload,
    /// Extra system instructions appended to the behaviour spec (sub-agent role).
    pub system_note: Option<String>,
    /// Recorded on approvals; default `chat:<session>`.
    pub origin: Option<String>,
    /// Start in the tainted state (a sub-agent inherits its parent's).
    pub start_tainted: bool,
    /// Background updates shown in the context; their presence taints the turn.
    pub background: Vec<String>,
    /// Memory lines passed in by a parent process (already formatted like
    /// recalled claims). A sub-agent running in its own process has an
    /// empty local bank, so the parent hands it the relevant context.
    pub memory_context: Vec<String>,
    /// Where the user's memory is recalled from; `None` is the agent's own
    /// database. A turn over a made-up world must neither see the real
    /// user's memory nor mix with it.
    pub memory_db: Option<Arc<Db>>,
    /// Loaded skill bodies, rendered as a stable context layer.
    pub skills: Vec<String>,
    /// When Some, the model may only call these tools (plus list_skills /
    /// load_skill, which are never filtered out). Set from the loaded
    /// skills' `tools` allowlists; None = no skill restriction.
    pub skill_tools: Option<Vec<String>>,
    /// Sub-agent settings; `None` = no `delegate` tools.
    pub delegation: Option<Delegation>,
    /// 0 for the main agent, 1 for its sub-agents, …
    pub depth: usize,
    /// `main` or the sub-agent run id (progress events).
    pub agent_id: String,
    /// P2: half-life in days for the recall decay (`[agent]
    /// salience_half_life_days`, default 90).
    pub salience_half_life_days: f64,
    /// D2: bind this agent's turns to a plan (re-anchoring + trajectory
    /// check). None = unbound; the turn loop never touches plans then.
    /// A sub-agent never inherits the parent's plan (its brief is its
    /// own task) — see `subagent::run`, which clears this.
    pub plan_id: Option<String>,
    /// D2: re-anchor every N steps while a plan is bound
    /// (`[agent] reanchor_every`, default [`crate::reanchor::DEFAULT_REANCHOR_EVERY`]).
    pub reanchor_every: usize,
    /// Turn-end completeness self-check: after a dispatched action or
    /// multiple lookup steps, when the model first tries to finish,
    /// intercept once and make it verify coverage against the user's
    /// request (see [`crate::completeness`]). In a direct chat it also
    /// asks, once and only if nothing was saved, whether something
    /// belongs in memory. Default on; each runs at most once per turn.
    pub completeness_check: bool,
    /// Direct writes with post-write observations are independently graded
    /// before this option is consulted. It controls only the extra attempt.
    /// Bounded self-remediation after a turn-end verification block:
    /// when every blocker is model-remediable and the turn has
    /// headroom, feed the missing-evidence list back once and let
    /// the model read back / continue / report honestly, then verify
    /// again. Releasing a direct-effect block requires a separate
    /// semantic grade of fresh readback evidence, even when optional
    /// L3 grading is disabled. See [`crate::verification_remediation`]. Default off
    /// until live validation decides the default.
    pub verification_remediation: bool,
    /// Return control to the caller after persisting a tool batch that queued
    /// an approval for this turn. The caller is responsible for resuming.
    pub yield_on_approval: bool,
    /// As above, limited to the approval queue's executor kind when the
    /// caller only handles one kind of approval.
    pub yield_on_approval_kind: Option<&'static str>,
    /// Give control back before the next model step once this many shared
    /// calls remain. A caller can spend the reserve in a separate turn.
    pub reserved_model_calls: u64,
    /// Offer the `todo_write` progress tool to the main agent (see
    /// [`crate::todo`]). Default on; turn off for models that track
    /// multi-step work internally and only pay context for the tool.
    pub todo_tools: bool,
    /// Pending parent steering messages for a child agent loop
    /// (sub-agent processes only; see [`crate::subagent::steer`]).
    /// The loop drains it at each step boundary and injects the
    /// merged texts as one user message. `None` for ordinary turns.
    pub steer_queue: Option<crate::subagent::SteerQueue>,
    /// Frozen acceptance contract for this agent's turns (the same
    /// items a plan task carries): the turn-end semantic grader
    /// takes its rubric from the NL items here, so the ReAct path
    /// and the plan path grade against one contract. Empty = no
    /// contract bound; the grader then falls back to the bound
    /// plan's NL items, else to the turn's own goal text.
    pub acceptance: Vec<AcceptanceItem>,
    /// L0 intent gate mode for this agent's turns. Off by default;
    /// callers set it from `HATCH_INTENT_GATE` (see
    /// `hatch_tools::IntentGateMode::configured`). Sub-agents do
    /// not inherit it in v1.
    pub intent_gate: hatch_tools::IntentGateMode,
    /// Automatic memory recall for each turn. Production always uses
    /// [`RecallMode::Auto`]; the other modes exist only so evaluations
    /// can compare recall strategies with everything else held equal.
    /// Not exposed in user configuration.
    pub recall: RecallMode,
    /// Check a proposed event's date against the dates the user named
    /// this turn (see [`crate::date_guard`]). A calendar-specific
    /// inference that has not passed acceptance: off by default and at
    /// every entry point until T10b replaces it with generic time
    /// constraints the tools declare.
    pub date_check: bool,
    /// The user's own request, when the turn input wraps it in runtime
    /// context (a scheduled task's trigger-time line). Checks of the
    /// model's actions against what the user said (`date_check`) read
    /// this instead of the input. `None`: the input is the user's text.
    pub request_text: Option<String>,
}

/// How a turn's memory context is assembled beyond the fixed profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecallMode {
    /// Profile claims plus BM25 recall over the remaining claims (default).
    #[default]
    Auto,
    /// Profile claims only: no automatic recall. The agent can still call
    /// `memory_search`. Evaluation-only.
    Off,
    /// The recall before commit a891e66: every tagged claim is excluded
    /// from recall (even ones beyond the profile limit), and exclusions
    /// are applied after taking the top results, so slots can go unfilled.
    /// Evaluation-only, to measure what that fix changed.
    LegacyExcludeAllTagged,
}

impl AgentConfig {
    /// §3.4 effective budget for a turn's whole context:
    /// `min(total_budget, window × ratio)`; unknown window → the
    /// absolute total only.
    pub fn effective_budget(&self) -> usize {
        crate::context_budget::effective_budget(
            self.total_budget,
            self.context_window,
            self.window_ratio,
        )
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        AgentConfig {
            user_name: "用户".into(),
            user_email: String::new(),
            tz: chrono_tz::Asia::Shanghai,
            max_steps: 24,
            repeat_ask_user: false,
            total_budget: crate::context_budget::DEFAULT_TOTAL_BUDGET,
            window_ratio: crate::context_budget::DEFAULT_WINDOW_RATIO,
            context_window: None,
            keep_tail_turns: 3,
            max_tokens: None,
            workload: Workload::Main,
            system_note: None,
            origin: None,
            start_tainted: false,
            background: Vec::new(),
            delegation: None,
            depth: 0,
            agent_id: "main".into(),
            memory_context: Vec::new(),
            memory_db: None,
            skills: Vec::new(),
            skill_tools: None,
            salience_half_life_days: 90.0,
            plan_id: None,
            reanchor_every: crate::reanchor::DEFAULT_REANCHOR_EVERY,
            completeness_check: true,
            verification_remediation: false,
            yield_on_approval: false,
            yield_on_approval_kind: None,
            reserved_model_calls: 0,
            todo_tools: true,
            steer_queue: None,
            acceptance: Vec::new(),
            intent_gate: hatch_tools::IntentGateMode::Off,
            recall: RecallMode::Auto,
            date_check: false,
            request_text: None,
        }
    }
}

/// One observable moment of a turn's step loop (M0): the hook the
/// durable task runtime attaches to record a bounded execution unit.
/// `Decision` fires after the model returns a tool batch and BEFORE
/// any call is dispatched, so a killed worker can resume from the
/// recorded batch; `Result` fires after each call's observation is
/// written to the session; `Answer` fires when the model answers
/// instead of calling tools.
#[derive(Clone, Debug)]
pub enum StepEvent {
    Decision {
        step: usize,
        calls: Vec<ToolCall>,
        /// Stable id of this turn (shared by every batch of the
        /// turn; persisted with the batch so recovery and the L0
        /// verdict cache keep the original turn identity).
        turn_id: String,
        /// Digest of the turn's intent text (the user message).
        intent_digest: String,
        /// The user intent bound to this turn, including any explicitly
        /// supplied prior task instruction and `ask_user` clarifications.
        /// Persisted with the batch so a resumed worker judges
        /// against the same intent instead of the raw prompt.
        /// Empty on records written before this field existed.
        intent_text: String,
        /// Whether the context was already tainted when this batch
        /// was decided (batch-start taint, persisted for recovery).
        tainted: bool,
    },
    Result {
        step: usize,
        call_id: String,
        /// Dispatch evidence for observers. Never infer approval from tool text.
        facts: Option<hatch_tools::DispatchFacts>,
        tool: String,
        content: String,
        trust: Trust,
    },
    Answer {
        step: usize,
        /// Final model candidate before turn verification can replace it.
        candidate: String,
        text: String,
    },
}

/// The identity and next decision index of a turn recovered from durable state.
pub struct TurnContinuation {
    pub turn_id: String,
    pub next_step: usize,
    pub started_at: hatch_core::time::Timestamp,
}

/// Per-turn knobs: streaming, cancellation and progress.
#[derive(Default)]
pub struct RunOptions<'o> {
    pub on_delta: Option<&'o mut StreamSink<'o>>,
    pub cancel: CancelToken,
    pub observer: Option<&'o Observer<'o>>,
    /// Durable-unit hook (M0): called for every step event above.
    /// `None` = this turn is not recorded (all existing callers).
    pub on_step_event: Option<&'o mut dyn FnMut(StepEvent)>,
    /// Images attached to this turn's user message, as
    /// `(base64 bytes, media type)` pairs. Empty for text-only turns.
    /// Callers validate them (see `hatch_core::image`) before the turn.
    pub images: Vec<(String, String)>,
}

/// A separate reviewer and the trusted earlier user instruction for an
/// explicitly continued task.
pub struct TurnIntentReview<'o> {
    pub judge: &'o dyn hatch_tools::IntentJudge,
    pub prior_user_intent: Option<&'o str>,
}
