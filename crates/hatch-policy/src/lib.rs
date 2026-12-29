//! `hatch-policy` — who may do what, and when to bother the user.
//!
//! * [`action`]    — action classes, reversibility and autonomy levels.
//! * [`outbound`]  — name heuristic for sends, and the plan-class re-check.
//! * [`approval_bypass`] — heuristic for tools that say they skip approval.
//! * [`gate`]      — the gatekeeper: Allow / RequireApproval / Deny.
//! * [`grants`]    — standing orders the user issues ("always OK to reply to my team").
//! * [`safety_floor`] — six shell command classes that are never auto-approved.
//! * [`approvals`] — the asynchronous approval queue (nothing ever blocks on stdin).
//! * [`revisions`] — replacing a pending proposal with a new version of it.
//! * [`proposals`] — viewing a proposal with its versions, and cancelling it.
//! * [`ledger`]    — idempotency ledger for external side effects.
//! * [`open_writes`] — writes whose end is not known, and the risk of repeating one.
//! * [`step_claims`] — which execution carries out each step of an approved plan.
//! * [`reconciliation`] — a user's account of actions with an unknown outcome.
//! * [`attention`] — interruption budget and quiet hours.

/// Execution policy version, pinned by a release (task 9).
/// Bump this when a gate rule changes — a release records the
/// version it was cut under, and a checkpoint records the version
/// it was written under, so a behaviour change is visible instead
/// of silent.
pub const POLICY_VERSION: &str = "1";

pub mod action;
pub mod approval_bypass;
pub mod approvals;
pub mod attention;
pub mod gate;
pub mod grants;
pub mod ledger;
pub mod open_writes;
pub mod outbound;
pub mod proposals;
pub mod reconciliation;
pub mod revisions;
pub mod safety_floor;
pub mod step_claims;
mod command_parse;
mod corrections;
mod shell_lex;
mod shell_lex_engine;

pub use action::{ActionClass, Autonomy, DataLabel, Reversibility};
pub use approvals::{
    action_effect, effect_of, execution_record, execution_record_of, ActionEffect, Approval,
    ApprovalQueue, ApprovalStatus, ExecutionRecord, LedgerAttempt, NewApproval, SubmitOutcome,
};
pub use approval_bypass::says_it_skips_approval;
pub use attention::{AttentionPolicy, Delivery, Notification, Notifier, Priority};
pub use gate::{ActionRequest, Decision, Gatekeeper, PolicyConfig};
pub use grants::{
    command_pattern_matches, host_pattern_matches, mcp_target, path_pattern_matches, split_mcp_target, third_party_pattern_matches,
    tool_subject, valid_third_party_pattern, Grant, GrantStore, NewGrant, POLICY_SUBJECT,
};
pub use ledger::{ActionLedger, LedgerState};
pub use open_writes::{OpenState, OpenWrite, ShownRisk, WritePlace, AUTO_REASON, RISK_REASON};
pub use outbound::{is_outbound_tool_name, recheck_class};
pub use proposals::{
    outcome_of, redacted as redacted_payload, CancelRefusal, Cancellation, Cancelled, ChangeOp, FieldChange, ProposalView,
    VersionSummary, PLAN_APPROVAL_KIND,
};
pub use reconciliation::Reconciled;
pub use revisions::{ProposalVersion, Revised, RevisionRefusal, RevisionRequest};
pub use safety_floor::{floor_reading, FloorReading, FloorRule};
pub use step_claims::{plan_scope, Advanced, Blocker, Claim, ClaimStatus, StepClaim, StepClaims};
