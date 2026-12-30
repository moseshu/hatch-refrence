//! Structured facts about one dispatched call.
//!
//! [`DispatchResult`](crate::DispatchResult) is what the model reads;
//! [`DispatchFacts`] is what the turn loop counts on. The branch of
//! dispatch that handled the call fills the facts in, so nothing a tool
//! or a fetched page writes into the result text can set them. Result
//! text is consulted in one direction only: a tool's own error envelope
//! turns a run into a failure. No text can turn a failure into a success.

use hatch_core::Trust;
use hatch_policy::{ActionClass, ActionEffect, ApprovalStatus};
use serde_json::Value;

/// Error kind recorded for a call that ran and reported its own failure
/// in its output instead of returning an error.
pub const IN_BAND_ERROR: &str = "tool_error";

/// What became of a dispatched call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// Nothing ran: unknown tool, malformed call, a policy, intent or
    /// bridge refusal, or an approval voided before execution.
    NotExecuted,
    /// A discovery call: it described tools and ran none of them.
    Discovered,
    /// A control call that read or withdrew a proposal: it ran no action,
    /// so it is neither a success nor evidence of one (see
    /// [`crate::control`]). A revision is `PendingApproval` instead.
    Controlled,
    /// Queued for the user; nothing ran yet.
    PendingApproval,
    /// Answered without running: an identical call already settled
    /// earlier in the turn. What kind of call it was (a search, a read, a
    /// write) is the earlier call's, not this outcome's.
    Intercepted,
    /// The same action was handled earlier, so this call ran nothing new.
    /// Carries that approval's status.
    AlreadyHandled(ApprovalStatus),
    /// Ran and reported success.
    Executed,
    /// Ran, or was attempted, and failed.
    Failed,
    /// Ran, and whether it took effect cannot be told.
    Unknown,
}

/// What a call did to the world, apart from how it ended. A call that
/// failed did not necessarily change nothing: a batch write may report an
/// error after its first item landed. Only a positive reason to believe
/// nothing happened counts as no effect: the call never ran, it only
/// read, it was refused before the tool was entered, or the executor
/// itself declared it did not attempt the action. Once a tool is running,
/// an ordinary error (invalid input, a denial, an HTTP failure, an MCP
/// `isError` result) does not show that: the error may come after part
/// of the work landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectStatus {
    /// Nothing changed, as far as can be shown.
    NoEffect,
    /// It ran and reported success.
    Applied,
    /// The executor reported that part of it took effect.
    PartiallyApplied,
    /// It may have changed something; nobody can tell what.
    Unknown,
}

/// Where a failure happened, relative to the tool doing its work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureStage {
    /// Before the tool or executor was entered: planning, review, the
    /// gate, queueing. A refusal kind there shows nothing ran.
    BeforeRun,
    /// Inside the tool or executor. Only its explicit "not attempted"
    /// (or "partially applied") says what happened; any other error
    /// leaves the effect unknown.
    InRun,
}

/// Error kinds a call is refused with before any tool runs: argument
/// validation, a state that does not allow it, a policy refusal, a rejected secret, a quota, missing
/// configuration, or an explicit "not attempted".
const DECLINED_KINDS: [&str; 7] = [
    "invalid",
    "conflict",
    "denied",
    "secret_rejected",
    "quota_exceeded",
    "config",
    "not_attempted",
];

/// Report the same uncertainty on lookup and when resuming an approval.
/// A failed preflight has no attempt, while a lost approval update can hide one.
pub fn uncertain_write(db: &hatch_store::Db, a: &hatch_policy::Approval) -> hatch_core::Result<bool> {
    use hatch_policy::{ExecutionRecord, LedgerAttempt};
    Ok(writes(a.class)
        && matches!(
            hatch_policy::execution_record(db, a)?,
            ExecutionRecord::Settled(ActionEffect::Uncertain)
                | ExecutionRecord::Unrecorded(LedgerAttempt::ReportedError | LedgerAttempt::Started)
        ))
}

impl EffectStatus {
    /// The effect of a call that failed with `kind` at `stage`.
    pub fn of_failure(class: Option<ActionClass>, kind: Option<&str>, stage: FailureStage) -> Self {
        if class.is_some_and(|c| !writes(c)) {
            return EffectStatus::NoEffect;
        }
        match (stage, kind) {
            (_, Some("not_attempted")) => EffectStatus::NoEffect,
            (_, Some("partially_applied")) => EffectStatus::PartiallyApplied,
            (FailureStage::BeforeRun, Some(k)) if DECLINED_KINDS.contains(&k) => {
                EffectStatus::NoEffect
            }
            _ => EffectStatus::Unknown,
        }
    }

    /// Something may have changed that nobody has accounted for: the
    /// action must not be replayed until it is reconciled.
    pub fn uncertain(self) -> bool {
        matches!(self, EffectStatus::PartiallyApplied | EffectStatus::Unknown)
    }
}

/// The structured record of one dispatched call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchFacts {
    /// The action class dispatch acted on: the plan's class, rechecked.
    /// `None` when the call never got that far.
    pub class: Option<ActionClass>,
    pub outcome: DispatchOutcome,
    /// The approval this call created or matched, if any.
    pub approval_id: Option<String>,
    /// The approval already existed: an identical action was queued or
    /// handled before this call.
    pub existed: bool,
    /// The structured error kind of a refusal or failure (`Error::kind`,
    /// `transient`, or [`IN_BAND_ERROR`]).
    pub error_kind: Option<String>,
    /// The call ran and returned no content.
    pub empty: bool,
    /// What the call did to the world (see [`EffectStatus`]).
    pub effect: EffectStatus,
}

impl DispatchFacts {
    /// A call that ran nothing.
    pub fn not_executed(class: Option<ActionClass>, error_kind: Option<String>) -> Self {
        DispatchFacts {
            class,
            outcome: DispatchOutcome::NotExecuted,
            approval_id: None,
            existed: false,
            error_kind,
            empty: false,
            effect: EffectStatus::NoEffect,
        }
    }

    /// A discovery call: tools were described, none ran.
    pub fn discovered() -> Self {
        DispatchFacts {
            outcome: DispatchOutcome::Discovered,
            ..DispatchFacts::not_executed(None, None)
        }
    }

    /// A control call that read or withdrew a proposal; no action ran.
    pub fn controlled(class: Option<ActionClass>) -> Self {
        DispatchFacts {
            outcome: DispatchOutcome::Controlled,
            ..DispatchFacts::not_executed(class, None)
        }
    }

    /// A call answered from an identical earlier one; nothing ran.
    pub fn intercepted(class: Option<ActionClass>) -> Self {
        DispatchFacts {
            outcome: DispatchOutcome::Intercepted,
            ..DispatchFacts::not_executed(class, None)
        }
    }

    /// A call that ran to completion and returned `content`: executed,
    /// unless the tool's own output reports an error.
    pub fn finished(
        class: ActionClass,
        approval_id: Option<String>,
        content: &str,
        trust: Trust,
    ) -> Self {
        let failed = output_reports_error(content, trust);
        // A reported failure is not a proof that nothing changed.
        let effect = if !writes(class) {
            EffectStatus::NoEffect
        } else if failed {
            EffectStatus::Unknown
        } else {
            EffectStatus::Applied
        };
        DispatchFacts {
            class: Some(class),
            outcome: if failed {
                DispatchOutcome::Failed
            } else {
                DispatchOutcome::Executed
            },
            approval_id,
            existed: false,
            error_kind: failed.then(|| IN_BAND_ERROR.to_string()),
            empty: content.trim().is_empty(),
            effect,
        }
    }

    /// A call routed through approval `approval_id` that ran (or was
    /// voided) right away: what it did is read with the shared rule from
    /// the approval and its ledger entry ([`hatch_policy::effect_of`]),
    /// never from the reply text, so every consumer reaches the same
    /// conclusion about the same action.
    pub fn of_approval(
        class: ActionClass,
        approval_id: String,
        effect: ActionEffect,
        status: ApprovalStatus,
        content: &str,
    ) -> Self {
        let base = DispatchFacts {
            approval_id: Some(approval_id),
            empty: content.trim().is_empty(),
            ..DispatchFacts::not_executed(Some(class), None)
        };
        match effect {
            ActionEffect::Applied => DispatchFacts {
                outcome: DispatchOutcome::Executed,
                effect: if writes(class) {
                    EffectStatus::Applied
                } else {
                    EffectStatus::NoEffect
                },
                ..base
            },
            ActionEffect::Uncertain => DispatchFacts {
                outcome: if status == ApprovalStatus::NeedsReview {
                    DispatchOutcome::Unknown
                } else {
                    DispatchOutcome::Failed
                },
                effect: if writes(class) {
                    EffectStatus::Unknown
                } else {
                    EffectStatus::NoEffect
                },
                error_kind: Some(IN_BAND_ERROR.to_string()),
                ..base
            },
            ActionEffect::NotRun => DispatchFacts {
                error_kind: Some("not_run".to_string()),
                ..base
            },
            ActionEffect::Waiting => DispatchFacts {
                outcome: DispatchOutcome::PendingApproval,
                ..base
            },
        }
    }

    /// A call that was attempted and failed with `kind` at `stage`:
    /// whether it may have changed something follows from where it
    /// failed and what the tool declared (see [`EffectStatus`]).
    pub fn failed(class: Option<ActionClass>, kind: Option<String>, stage: FailureStage) -> Self {
        let effect = EffectStatus::of_failure(class, kind.as_deref(), stage);
        DispatchFacts {
            outcome: if matches!(kind.as_deref(), Some("unknown_outcome" | "partially_applied")) {
                DispatchOutcome::Unknown
            } else {
                DispatchOutcome::Failed
            },
            effect,
            ..DispatchFacts::not_executed(class, kind)
        }
    }

    /// The call ran, or was attempted: executed, failed or unknown.
    pub fn ran(&self) -> bool {
        matches!(
            self.outcome,
            DispatchOutcome::Executed | DispatchOutcome::Failed | DispatchOutcome::Unknown
        )
    }

    /// The call ran and reported success.
    pub fn succeeded(&self) -> bool {
        self.outcome == DispatchOutcome::Executed
    }

    /// The call ended in an error: a refusal, a failure, or an unknown
    /// outcome. A search, a queued approval or an earlier handling is not
    /// an error; every error path records its kind.
    pub fn is_error(&self) -> bool {
        self.error_kind.is_some()
    }

    /// Whether the call may have changed state: it applied, or its effect
    /// is unknown (a write that failed part-way may still have left
    /// something behind).
    pub fn may_have_written(&self) -> bool {
        self.effect != EffectStatus::NoEffect
    }
}

/// Whether an action of this class can change state.
pub(crate) fn writes(class: ActionClass) -> bool {
    !matches!(
        class,
        ActionClass::ReadPersonal | ActionClass::FetchWeb | ActionClass::BrowseLocal
    )
}

/// Whether a tool's own output says the call failed. Only the output's
/// envelope counts, never words inside it:
///
/// * a whole-output JSON object with `"isError": true` (the MCP result
///   envelope), from any source;
/// * from Hatch's own tools (any trust but `Untrusted`), a whole-output
///   JSON object with a non-empty `error` field, or text that starts with
///   `ERROR`, the prefix they use for failures.
///
/// A page, mail or file that merely mentions an error, or quotes an
/// envelope inside other text, is not a failure.
pub fn output_reports_error(content: &str, trust: Trust) -> bool {
    let text = content.trim();
    let own = trust != Trust::Untrusted;
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => {
            map.get("isError").and_then(Value::as_bool) == Some(true)
                || (own
                    && map
                        .get("error")
                        .is_some_and(|e| !e.is_null() && e.as_str().is_none_or(|s| !s.is_empty())))
        }
        _ => own && text.starts_with("ERROR"),
    }
}

#[cfg(test)]
#[path = "../tests/unit/dispatch_facts.rs"]
mod tests;
