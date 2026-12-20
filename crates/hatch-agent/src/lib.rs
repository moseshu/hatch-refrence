//! `hatch-agent` — the conversational loop.
//!
//! * [`prompt`]     — the behaviour spec (versioned by content hash).
//! * [`reanchor`]   — D2: plan anchor rendering + trajectory (coverage /
//!   drift) checks against a bound plan.
//! * [`recall`]     — memory recall for a turn (moved out of `agent` so
//!   that file stays under the line limit).
//! * [`turn_plan`]  — one turn's plan bookkeeping: the bound plan
//!   snapshot, the calls made so far, and stop-on-drift enforcement.
//! * [`session`]    — persisted transcripts with trust labels and compaction marks.
//! * [`assemble`]   — layered context: spec → profile → recalled memory → summary → history.
//! * [`system_prompt`] — system-prompt rendering (stable prefix + volatile tail) and per-layer estimated token counts.
//! * [`compaction`] — summarise old turns at user-message boundaries, keep the tail verbatim.
//! * [`worker`]     — the same compaction as a scheduler job: the turn loop
//!   only enqueues it, a background worker does the summarising.
//! * [`agent`]      — the turn loop. Tool calls go through the gate; actions that
//!   need consent are queued and the loop continues — it never blocks on the user.
//! * [`config`]     — per-agent settings ([`AgentConfig`]) and per-turn knobs ([`RunOptions`]).
//! * [`report`]     — stop reasons (answered / step limit / budget / error / cancelled) and receipts.
//! * [`progress`]   — short live progress lines for the CLI and the run store.
//! * [`subagent`]   — delegation: types, runs, parallel execution, handoffs.
//! * [`resolved_call`] — a model call resolved to the call it runs (direct
//!   or through `use_tool`), read by every consumer of call identity.

pub mod agent;
pub mod assemble;
pub mod bridge;
mod budget_wrapup;
pub mod bridge_call;
pub mod checkpoint;
pub mod compact_trigger;
pub mod compaction;
pub mod completeness;
pub mod config;
pub mod date_guard;
pub mod event_revision;
pub mod independent_grader;
pub mod intent_judge;
pub mod context_budget;
pub mod progress;
pub mod prompt;
pub mod reanchor;
pub mod recall;
pub mod report;
pub mod resolved_call;
pub mod session;
pub mod streak;
pub mod subagent;
pub mod system_prompt;
pub mod todo;
pub mod turn_plan;
pub mod unanswered;
pub mod verification_remediation;
pub mod worker;

pub use agent::{Agent, AgentConfig, RecallMode, RunOptions, StepEvent, TaskEvidence};
pub use config::TurnIntentReview;
pub use checkpoint::{
    create_checkpoint, get_checkpoint, list_checkpoints, restore_checkpoint, Checkpoint,
    CheckpointRestoreReport,
};
pub use progress::{Observer, Progress, ProgressKind};
pub use report::{StopReason, TurnReport};
pub use subagent::{
    AgentType, ChildRegistry, ControlOutcome, Delegation, PendingHandoff, RegistryEntry, RunRecord, RunStatus, RunStore, SpawnMode,
    TypeRegistry,
};
pub use session::{RewindReport, SessionInfo, SessionStore, StoredMessage, TranscriptRow};

mod verification;
