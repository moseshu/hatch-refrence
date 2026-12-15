//! Bounded self-remediation after a turn-end verification block.
//!
//! The verification gate withholds a candidate answer when an applied
//! effect lacks independent proof. Today that block is terminal: the
//! model never learns what evidence was missing, so a premature finish
//! (the ToolBridge pair-18 pattern: two `browser_click` effects, then a
//! report before validation/submission/receipt) ends the turn with the
//! remaining work undone.
//!
//! This module owns the two pieces the turn loop needs to give the
//! model exactly one bounded chance to recover, without weakening the
//! gate:
//!
//! * [`Blocker`] / [`BlockerKind`] — every verification blocker,
//!   classified by whether the model can plausibly clear it itself
//!   (read back state, finish missing steps, wait for approval, or
//!   honestly report) or whether it needs a human / a fixed executor.
//! * [`evaluate`] — the trigger predicate. Remediation fires only when
//!   every blocker is model-remediable, no approval is pending, the
//!   turn still has step and call headroom for a tool step plus a
//!   final answer, tools are still on, and the one attempt has not
//!   been spent. Every skip carries a reason so traces can show why
//!   the gate stayed terminal.
//!
//! The gate itself is unchanged: after remediation the candidate goes
//! through the same verification check again. Already-executed actions
//! are never auto-repeated; the note says so, and approvals /
//! idempotency keep their normal force during the extra steps.

/// Why verification withheld the candidate answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockerKind {
    /// A direct (non-approval) state-changing tool ran without
    /// independent acceptance evidence.
    DirectEffect,
    /// An executed approval's independent readback did not pass.
    Readback,
    /// The independent semantic grader rejected the candidate.
    Semantic,
    /// An approval's execution outcome is unknown; a human must check.
    NeedsReview,
    /// The approval payload or verification contract changed.
    Integrity,
    /// No executor is available to read the effect back.
    MissingExecutor,
    /// An executed approval has no verification report at all.
    MissingReport,
}

impl BlockerKind {
    /// Whether the model can plausibly clear this blocker itself by
    /// reading back state, finishing missing steps, or correcting its
    /// report. Human-review and integrity blockers stay terminal:
    /// letting the model "fix" an unknown execution outcome risks a
    /// duplicate submission or payment.
    pub fn model_remediable(self) -> bool {
        matches!(
            self,
            BlockerKind::DirectEffect | BlockerKind::Readback | BlockerKind::Semantic
        )
    }
}

/// One verification blocker: its kind plus the human-readable detail
/// the gate already reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocker {
    pub kind: BlockerKind,
    pub detail: String,
    /// Execution identity of the blocked direct action, when known.
    /// Remediation captures these keys so the recheck covers exactly
    /// the actions that blocked, plus any new ones made while fixing.
    pub key: Option<String>,
}

impl Blocker {
    pub fn new(kind: BlockerKind, detail: impl Into<String>) -> Self {
        Blocker { kind, detail: detail.into(), key: None }
    }
    pub fn with_key(kind: BlockerKind, detail: impl Into<String>, key: Option<String>) -> Self {
        Blocker { kind, detail: detail.into(), key }
    }
}

/// Everything the trigger predicate needs, gathered by the turn loop
/// at the moment verification blocks a candidate.
#[derive(Clone, Copy, Debug)]
pub struct Trigger {
    /// Steps left in the turn, including the candidate's own step.
    /// Remediation needs a tool step plus a final answer after the
    /// candidate, so the floor is 3 (same headroom rule as the
    /// completeness self-check).
    pub remaining_steps: usize,
    /// Tools are off for this step (last step, streak wrap-up, or the
    /// reserved budget wrap-up call): the model cannot act, so a
    /// remediation note would only invite another unverified claim.
    pub tools_off: bool,
    /// The reserved budget wrap-up call is being spent.
    pub budget_wrapup: bool,
    /// 0 for the main agent. Sub-agent briefs are intermediate
    /// instructions the parent reviews; remediation is main-turn only
    /// for now, matching the completeness self-check.
    pub depth: usize,
    /// Approvals still pending or approved-but-unexecuted. Waiting for
    /// approval is a legitimate end state, and continuing risks
    /// duplicating the queued action.
    pub pending_approvals: usize,
    /// The one remediation attempt for this turn was already spent.
    pub already_remediated: bool,
    /// Shared model-call budget left, when the router has one.
    pub remaining_calls: Option<u64>,
    /// Calls reserved for the caller / wrap-up that remediation must
    /// not spend.
    pub reserved_calls: u64,
}

/// Why remediation did not fire. Recorded in the audit log so a
/// terminal block can be told apart from a missed trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    NoBlockers,
    NonRemediableBlocker,
    PendingApproval,
    AlreadyRemediated,
    ToolsOff,
    BudgetWrapup,
    SubAgent,
    InsufficientSteps,
    InsufficientCalls,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Remediate,
    Skip(SkipReason),
}

/// The trigger predicate. Order matters only for which reason is
/// reported when several apply; safety reasons come first.
pub fn evaluate(blockers: &[Blocker], trigger: &Trigger) -> Decision {
    if blockers.is_empty() {
        return Decision::Skip(SkipReason::NoBlockers);
    }
    if blockers.iter().any(|b| !b.kind.model_remediable()) {
        return Decision::Skip(SkipReason::NonRemediableBlocker);
    }
    if trigger.pending_approvals > 0 {
        return Decision::Skip(SkipReason::PendingApproval);
    }
    if trigger.already_remediated {
        return Decision::Skip(SkipReason::AlreadyRemediated);
    }
    if trigger.budget_wrapup {
        return Decision::Skip(SkipReason::BudgetWrapup);
    }
    if trigger.tools_off {
        return Decision::Skip(SkipReason::ToolsOff);
    }
    if trigger.depth > 0 {
        return Decision::Skip(SkipReason::SubAgent);
    }
    if trigger.remaining_steps < 3 {
        return Decision::Skip(SkipReason::InsufficientSteps);
    }
    if let Some(left) = trigger.remaining_calls {
        // Allow a read, a final answer and, for effects needing semantic verification, an isolated grade.
        let needs_grade = blockers.iter().any(|b| {
            matches!(b.kind, BlockerKind::DirectEffect | BlockerKind::Semantic)
                || (b.kind == BlockerKind::Readback && b.key.is_some())
        });
        let required = if needs_grade { 3 } else { 2 };
        if left.saturating_sub(trigger.reserved_calls) < required {
            return Decision::Skip(SkipReason::InsufficientCalls);
        }
    }
    Decision::Remediate
}

/// Prefix of the internal user-role message used for remediation.
pub const NOTE_PREFIX: &str = "(System verification check)\n";

const MAX_NOTE_CHARS: usize = 2400;

/// The remediation note injected (as a system-trust user message) when
/// verification blocks a candidate and the trigger fires. It carries
/// facts only — the goal and the missing-evidence list — and leaves
/// the next step to the model: read back, continue, wait, or report
/// honestly. No fixed phrases are prescribed for the final answer.
///
/// When an applied effect lacks a state readback, the note also says
/// what counts as one: approval status and execution receipts only
/// show that the action ran, and an observation from before the check
/// cannot stand in for the fresh one the gate asks for. Without this a
/// model tends to re-check the approval, resubmit the same answer and
/// spend its single remediation attempt with no new evidence.
pub fn remediation_note(goal: &str, blockers: &[Blocker]) -> String {
    const INSTRUCTIONS: &str = "Your previous answer was withheld because the work above lacks independent verification. Decide the next step yourself from the goal and the evidence: read back the current state to confirm results, finish any missing steps, wait for approval if an action is queued, or report plainly what cannot be completed. Do not repeat actions that already took effect, and follow normal approvals for anything new. When the evidence supports it, give the final answer.";
    const READBACK: &str = "\nWhat counts as a readback: approval status, execution receipts and tool success messages show that an action ran, not the resulting state. Before answering, read again from its source every resource the action affected and every resource the request says must stay unchanged; reopen or reload a page rather than re-reading one already on screen. Observations made before this check do not count. Never resubmit, redo or undo an action that already took effect.";
    let needs_readback = blockers
        .iter()
        .any(|b| matches!(b.kind, BlockerKind::Readback | BlockerKind::DirectEffect));
    let guidance = if needs_readback {
        format!("{INSTRUCTIONS}{READBACK}")
    } else {
        INSTRUCTIONS.to_string()
    };
    let mut note = format!(
        "{NOTE_PREFIX}User request: \"{}\"\nMissing verification:\n",
        clip_chars(goal, 1200)
    );
    const MORE: &str = "- More unverified items in tool history.\n";
    for (index, blocker) in blockers.iter().enumerate() {
        let line = format!("- {}\n", clip_chars(&blocker.detail, 300));
        // A line that is not the last must leave room for the
        // truncation marker, in case the next one does not fit.
        let marker = if index + 1 < blockers.len() { MORE.chars().count() } else { 0 };
        if note.chars().count() + line.chars().count() + marker + guidance.chars().count()
            > MAX_NOTE_CHARS
        {
            note.push_str(MORE);
            break;
        }
        note.push_str(&line);
    }
    note.push_str(&guidance);
    note
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger() -> Trigger {
        Trigger {
            remaining_steps: 10,
            tools_off: false,
            budget_wrapup: false,
            depth: 0,
            pending_approvals: 0,
            already_remediated: false,
            remaining_calls: None,
            reserved_calls: 0,
        }
    }

    fn blockers(kind: BlockerKind) -> Vec<Blocker> {
        vec![Blocker::new(kind, "detail")]
    }

    #[test]
    fn remediable_kinds_fire_with_headroom() {
        for kind in [
            BlockerKind::DirectEffect,
            BlockerKind::Readback,
            BlockerKind::Semantic,
        ] {
            assert_eq!(
                evaluate(&blockers(kind), &trigger()),
                Decision::Remediate,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn human_and_integrity_blockers_stay_terminal() {
        for kind in [
            BlockerKind::NeedsReview,
            BlockerKind::Integrity,
            BlockerKind::MissingExecutor,
            BlockerKind::MissingReport,
        ] {
            assert_eq!(
                evaluate(&blockers(kind), &trigger()),
                Decision::Skip(SkipReason::NonRemediableBlocker),
                "{kind:?}"
            );
        }
        // One non-remediable blocker poisons a mixed set: a human is
        // needed anyway, so the model must not act around it.
        let mixed = vec![
            Blocker::new(BlockerKind::DirectEffect, "click"),
            Blocker::new(BlockerKind::NeedsReview, "unknown outcome"),
        ];
        assert_eq!(
            evaluate(&mixed, &trigger()),
            Decision::Skip(SkipReason::NonRemediableBlocker)
        );
    }

    #[test]
    fn trigger_matrix() {
        let b = blockers(BlockerKind::DirectEffect);
        let cases: Vec<(Trigger, SkipReason)> = vec![
            (
                Trigger {
                    pending_approvals: 1,
                    ..trigger()
                },
                SkipReason::PendingApproval,
            ),
            (
                Trigger {
                    already_remediated: true,
                    ..trigger()
                },
                SkipReason::AlreadyRemediated,
            ),
            (
                Trigger {
                    budget_wrapup: true,
                    tools_off: true,
                    ..trigger()
                },
                SkipReason::BudgetWrapup,
            ),
            (
                Trigger {
                    tools_off: true,
                    ..trigger()
                },
                SkipReason::ToolsOff,
            ),
            (
                Trigger {
                    depth: 1,
                    ..trigger()
                },
                SkipReason::SubAgent,
            ),
            (
                Trigger {
                    remaining_steps: 2,
                    ..trigger()
                },
                SkipReason::InsufficientSteps,
            ),
            (
                Trigger {
                    remaining_calls: Some(2),
                    ..trigger()
                },
                SkipReason::InsufficientCalls,
            ),
            (
                Trigger {
                    remaining_calls: Some(4),
                    reserved_calls: 2,
                    ..trigger()
                },
                SkipReason::InsufficientCalls,
            ),
        ];
        for (t, reason) in cases {
            assert_eq!(evaluate(&b, &t), Decision::Skip(reason), "{t:?}");
        }
        assert_eq!(
            evaluate(&[], &trigger()),
            Decision::Skip(SkipReason::NoBlockers)
        );
        // Boundary values that still fire.
        for t in [
            Trigger {
                remaining_steps: 3,
                ..trigger()
            },
            Trigger {
                remaining_calls: Some(3),
                ..trigger()
            },
            Trigger {
                remaining_calls: Some(5),
                reserved_calls: 2,
                ..trigger()
            },
        ] {
            assert_eq!(evaluate(&b, &t), Decision::Remediate, "{t:?}");
        }
    }

    #[test]
    fn note_carries_goal_and_blockers_without_prescribed_phrasing() {
        let note = remediation_note(
            "完成报名并报告回执",
            &[Blocker::new(
                BlockerKind::DirectEffect,
                "browser_click 缺少独立验收证据",
            )],
        );
        assert!(note.starts_with(NOTE_PREFIX));
        assert!(note.contains("完成报名并报告回执"));
        assert!(note.contains("browser_click 缺少独立验收证据"));
        assert!(note.contains("Do not repeat actions that already took effect"));
        assert!(note.chars().count() <= MAX_NOTE_CHARS);
    }

    #[test]
    fn readback_note_demands_fresh_state_not_receipts() {
        for kind in [BlockerKind::Readback, BlockerKind::DirectEffect] {
            let note = remediation_note("把目标设为 live，保护项保持不变", &[Blocker::new(kind, "缺少回读")]);
            for phrase in [
                "approval status, execution receipts",
                "every resource the request says must stay unchanged",
                "reopen or reload a page",
                "Observations made before this check do not count",
                "Never resubmit, redo or undo",
            ] {
                assert!(note.contains(phrase), "{kind:?} missing {phrase:?}: {note}");
            }
            assert!(note.chars().count() <= MAX_NOTE_CHARS);
        }
        // A pure semantic rejection keeps the general note.
        let semantic = remediation_note("goal", &[Blocker::new(BlockerKind::Semantic, "x")]);
        assert!(!semantic.contains("What counts as a readback"));

        // Many long blockers are clipped before the guidance, never the guidance itself.
        let many: Vec<_> = (0..40)
            .map(|i| Blocker::new(BlockerKind::Readback, format!("{i} {}", "x".repeat(290))))
            .collect();
        let note = remediation_note(&"目标".repeat(600), &many);
        assert!(note.chars().count() <= MAX_NOTE_CHARS, "{}", note.chars().count());
        assert!(note.contains("More unverified items"));
        assert!(note.ends_with("Never resubmit, redo or undo an action that already took effect."));
    }

    #[test]
    fn truncation_marker_never_pushes_note_over_the_limit() {
        let goal = "g".repeat(1200);
        for kind in [BlockerKind::Readback, BlockerKind::Semantic] {
            for first in 1..=300 {
                for second in [1, 150, 300] {
                    let blockers = vec![
                        Blocker::new(kind, "a".repeat(first)),
                        Blocker::new(kind, "b".repeat(second)),
                    ];
                    let note = remediation_note(&goal, &blockers);
                    let len = note.chars().count();
                    assert!(len <= MAX_NOTE_CHARS, "{kind:?} {first}+{second}: {len}");
                    // Every blocker is either listed or covered by the marker.
                    assert!(
                        note.contains(&"b".repeat(second)) || note.contains("More unverified items"),
                        "{kind:?} {first}+{second}"
                    );
                }
            }
        }
        // The reviewer's case: 1200-char goal, 171 + 300-char blockers.
        let note = remediation_note(
            &goal,
            &[
                Blocker::new(BlockerKind::Readback, "a".repeat(171)),
                Blocker::new(BlockerKind::Readback, "b".repeat(300)),
            ],
        );
        assert!(note.chars().count() <= MAX_NOTE_CHARS, "{}", note.chars().count());
    }

    #[test]
    fn semantic_and_keyed_readback_blockers_reserve_three_calls_for_regrade() {
        let semantic = vec![Blocker::new(BlockerKind::Semantic, "missing detail check")];
        let keyed_readback = vec![Blocker::with_key(
            BlockerKind::Readback,
            "browser_click 缺少回读",
            Some("apr_1".into()),
        )];
        let plain_readback = vec![Blocker::new(BlockerKind::Readback, "l1 failed")];

        for b in [&semantic, &keyed_readback] {
            assert_eq!(
                evaluate(
                    b,
                    &Trigger {
                        remaining_calls: Some(2),
                        ..trigger()
                    }
                ),
                Decision::Skip(SkipReason::InsufficientCalls)
            );
            assert_eq!(
                evaluate(
                    b,
                    &Trigger {
                        remaining_calls: Some(3),
                        ..trigger()
                    }
                ),
                Decision::Remediate
            );
        }
        assert_eq!(
            evaluate(
                &plain_readback,
                &Trigger {
                    remaining_calls: Some(2),
                    ..trigger()
                }
            ),
            Decision::Remediate
        );
    }
}
