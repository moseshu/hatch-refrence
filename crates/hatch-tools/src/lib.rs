//! `hatch-tools` — what the assistant can do, and the single path every
//! side effect takes.
//!
//! * [`tool`]      — the `Tool` trait, context and registry.
//! * [`builtin`]   — memory, calendar, mail, proposal, file, shell and web tools.
//! * [`workspace`] — the path guard every file tool and command goes through.
//! * [`checkpoint`] — snapshots taken before any file is modified.
//! * [`ws_exec`]   — executors for file writes, sandboxed commands and web access.
//! * [`browser_exec`] — executors for approved browser actions (open, click / submit).
//! * [`executors`] — code that performs approved actions (send mail, create event).
//! * [`dispatch`]  — gate → approval queue → executor, used by both the chat
//!   agent and the triage workflow, so there is exactly one way to cause an
//!   external effect.
//! * [`dispatch_facts`] — what a dispatched call actually did, as structured
//!   facts beside the text the model reads.

pub mod args_schema;
pub mod ask_exec;
pub mod browser_exec;
pub mod builtin;
pub mod checkpoint;
pub mod connector;
pub mod diff;
pub mod dispatch;
pub mod dispatch_facts;
pub mod execution;
pub mod executors;
mod evidence_readers;
pub mod glob;
pub mod google_event;
pub mod intent;
pub mod operation;
pub mod schedule_exec;
pub mod tool;
pub mod web;
pub mod verification;
pub mod workspace;
pub mod ws_exec;

pub use ask_exec::AskUserExecutor;
pub use browser_exec::{BrowserClickExecutor, BrowserOpenExecutor};
pub use checkpoint::{Checkpoint, CheckpointStore};
pub use connector::{connector_tool, connector_tools, ConnectorCallExecutor, ConnectorTool};
pub use dispatch::{
    dispatch_call, dispatch_call_observed, dispatch_call_with_facts, dispatch_operation, route_action,
    route_action_with, BeforeRun, DispatchResult, RouteOutcome, RunPath,
};
pub use dispatch::control;
pub use dispatch::revision::{
    cancel_pending, revise_pending, view_proposal, RevisionCall, REVISION_REASON,
};
pub use dispatch_facts::{DispatchFacts, DispatchOutcome, EffectStatus, FailureStage};
pub use execution::{Admission, RunBasis, StepScope};
pub use executors::{
    execute_approved, execute_approved_with, ActionExecutor, CreateEventExecutor, CurrentVersion,
    EmailPayload, EventPayload, ExecContext, ExecOutcome, ExecutorRegistry, SendEmailExecutor,
    PAYLOAD_VERSION_KEY,
};
pub use google_event::CreateGoogleEventExecutor;
pub use intent::{
    Counterfactual, IntentFailure, IntentGateMode, IntentJudge, IntentJudgeInput, IntentJudgement,
    IntentReview, IntentVerdict, IntentVerdictStore, PreparedActionView, VerdictRecord,
};
pub use schedule_exec::{CreateJobExecutor, DeleteJobExecutor};
pub use tool::{ImageAttachment, PlannedAction, Registry, Tool, ToolContext, ToolOutput};
pub use workspace::Workspace;
pub use ws_exec::{ExecCommandExecutor, FetchUrlExecutor, WebSearchExecutor, WriteFileExecutor};
