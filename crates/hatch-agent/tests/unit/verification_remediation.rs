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
