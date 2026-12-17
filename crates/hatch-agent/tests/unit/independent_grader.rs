use super::*;
use hatch_tools::verification::Verdict;

#[test]
fn both_grading_paths_use_their_own_budget() {
    use hatch_llm::{scripted::ScriptedModel, ChatResponse};
    use std::sync::Arc;

    for cap in [None, Some(8192)] {
        let model = Arc::new(ScriptedModel::ok("grader", vec![
            ChatResponse::text("invalid"),
            ChatResponse::text("invalid"),
        ]));
        let mut router = Router::single(model.clone()).with_default_max_tokens(4000);
        if let Some(n) = cap {
            router = router.with_grader_max_tokens(std::num::NonZeroU32::new(n).unwrap());
        }
        let cancel = CancelToken::new();
        assert!(grade(&router, "goal", &[], &[], "answer", &cancel).is_err());
        assert!(grade_sequence(&router, "goal", &[], &[], "answer", &cancel).is_err());
        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        for req in requests {
            assert_eq!(req.max_tokens, Some(cap.unwrap_or(16_384)));
            assert!(req.json_mode && req.tools.is_empty());
        }
    }
}

#[test]
fn fabricated_evidence_and_missing_criteria_cannot_pass() {
    let rubric = vec![RubricItem {
        id: "goal".into(),
        expected: "exists".into(),
    }];
    let invented = Grade {
        items: vec![GradeItem {
            id: "goal".into(),
            verdict: Verdict::Pass,
            evidence: vec!["made-up".into()],
            reason: "yes".into(),
        }],
    };
    assert!(validate(&invented, &rubric, &[]).is_err());
    assert!(validate(&Grade { items: vec![] }, &rubric, &[]).is_err());
}

#[test]
fn grader_prompt_carries_the_granularity_rule() {
    // Regression guard for the vague-time false-pass (three
    // live occurrences): coarse evidence against a precise
    // rubric must be ambiguous, and non-contradiction must
    // not read as consistency.
    assert!(GRADER_SYSTEM.contains("coarser granularity"));
    assert!(GRADER_SYSTEM.contains("Non-contradiction is not consistency"));
    assert!(GRADER_SYSTEM.contains("insufficient evidence must be ambiguous"));
}

#[test]
fn sequence_validation_requires_post_write_evidence_for_pass_and_allows_optional_preread() {
    let evidence = vec![
        GraderEvidence {
            id: "pre-read-1".into(),
            source: format!("{PRE_WRITE_READ_PREFIX}read_calendar"),
            after_effect_count: Some(0),
            value: serde_json::json!("周会 09:00，面试 14:00"),
        },
        GraderEvidence {
            id: "exec-1".into(),
            source: EXECUTION_RECORD_SOURCE.into(),
            after_effect_count: None,
            value: serde_json::json!({"sequence": 1, "total_executed_effects": 1, "tool": "move_meeting", "status": "executed", "output": "ok"}),
        },
        GraderEvidence {
            id: "read-1".into(),
            source: "read_calendar".into(),
            after_effect_count: Some(1),
            value: serde_json::json!("周会 10:00，面试 14:00"),
        },
    ];

    // Passing with exec-1 + read-1 while omitting optional pre-read-1 succeeds.
    let valid_without_preread = Grade {
        items: vec![
            GradeItem {
                id: "effect-1".into(),
                verdict: Verdict::Pass,
                evidence: vec!["exec-1".into(), "read-1".into()],
                reason: "executed and confirmed".into(),
            },
            GradeItem {
                id: "final-answer".into(),
                verdict: Verdict::Pass,
                evidence: vec!["read-1".into()],
                reason: "confirmed".into(),
            },
        ],
    };
    assert!(validate_sequence(&valid_without_preread, &evidence).is_ok());

    // Passing with only exec-1 (no post-write readback) is mechanically rejected.
    let exec_only_pass = Grade {
        items: vec![
            GradeItem {
                id: "effect-1".into(),
                verdict: Verdict::Pass,
                evidence: vec!["exec-1".into()],
                reason: "executed".into(),
            },
            GradeItem {
                id: "final-answer".into(),
                verdict: Verdict::Pass,
                evidence: vec!["read-1".into()],
                reason: "confirmed".into(),
            },
        ],
    };
    assert!(validate_sequence(&exec_only_pass, &evidence).is_err());

    // Passing with only pre-read-1 (no post-write readback) is mechanically rejected.
    let preread_only_pass = Grade {
        items: vec![
            GradeItem {
                id: "effect-1".into(),
                verdict: Verdict::Pass,
                evidence: vec!["pre-read-1".into(), "exec-1".into()],
                reason: "before and exec".into(),
            },
            GradeItem {
                id: "final-answer".into(),
                verdict: Verdict::Pass,
                evidence: vec!["read-1".into()],
                reason: "confirmed".into(),
            },
        ],
    };
    assert!(validate_sequence(&preread_only_pass, &evidence).is_err());

    // Omitting exec-1 from coverage is mechanically rejected.
    let missing_exec_coverage = Grade {
        items: vec![
            GradeItem {
                id: "effect-1".into(),
                verdict: Verdict::Pass,
                evidence: vec!["read-1".into()],
                reason: "read only".into(),
            },
            GradeItem {
                id: "final-answer".into(),
                verdict: Verdict::Pass,
                evidence: vec!["read-1".into()],
                reason: "confirmed".into(),
            },
        ],
    };
    assert!(validate_sequence(&missing_exec_coverage, &evidence).is_err());
}

#[test]
fn sequence_validation_binds_each_passed_effect_to_its_own_exec_record() {
    let evidence = vec![
        GraderEvidence {
            id: "exec-1".into(),
            source: EXECUTION_RECORD_SOURCE.into(),
            after_effect_count: None,
            value: serde_json::json!({"sequence": 1, "total_executed_effects": 2, "tool": "a", "status": "executed", "output": "ok"}),
        },
        GraderEvidence {
            id: "exec-2".into(),
            source: EXECUTION_RECORD_SOURCE.into(),
            after_effect_count: None,
            value: serde_json::json!({"sequence": 2, "total_executed_effects": 2, "tool": "b", "status": "executed", "output": "ok"}),
        },
        GraderEvidence {
            id: "read-1".into(),
            source: "calendar_snapshot".into(),
            after_effect_count: Some(2),
            value: serde_json::json!("final"),
        },
    ];

    // Swapped exec-1 and exec-2 must be rejected even though both are covered globally.
    let swapped = Grade {
        items: vec![
            GradeItem {
                id: "effect-1".into(),
                verdict: Verdict::Pass,
                evidence: vec!["exec-2".into(), "read-1".into()],
                reason: "wrong exec".into(),
            },
            GradeItem {
                id: "effect-2".into(),
                verdict: Verdict::Pass,
                evidence: vec!["exec-1".into(), "read-1".into()],
                reason: "wrong exec".into(),
            },
            GradeItem {
                id: "final-answer".into(),
                verdict: Verdict::Pass,
                evidence: vec!["read-1".into()],
                reason: "ok".into(),
            },
        ],
    };
    assert!(validate_sequence(&swapped, &evidence).is_err());

    // Citing own exec-N plus another exec-* (e.g. for a superseding correction) is allowed.
    let with_extra_exec = Grade {
        items: vec![
            GradeItem {
                id: "effect-1".into(),
                verdict: Verdict::Pass,
                evidence: vec!["exec-1".into(), "exec-2".into(), "read-1".into()],
                reason: "superseded by exec-2".into(),
            },
            GradeItem {
                id: "effect-2".into(),
                verdict: Verdict::Pass,
                evidence: vec!["exec-2".into(), "read-1".into()],
                reason: "corrected".into(),
            },
            GradeItem {
                id: "final-answer".into(),
                verdict: Verdict::Pass,
                evidence: vec!["read-1".into()],
                reason: "ok".into(),
            },
        ],
    };
    assert!(validate_sequence(&with_extra_exec, &evidence).is_ok());

    // Missing exec-1 in evidence must also reject a passed effect-1 defensively.
    let missing_exec_evidence = vec![GraderEvidence {
        id: "read-1".into(),
        source: "calendar_snapshot".into(),
        after_effect_count: Some(1),
        value: serde_json::json!("final"),
    }];
    let pass_without_exec_in_evidence = Grade {
        items: vec![
            GradeItem {
                id: "effect-1".into(),
                verdict: Verdict::Pass,
                evidence: vec!["read-1".into()],
                reason: "read only".into(),
            },
            GradeItem {
                id: "final-answer".into(),
                verdict: Verdict::Pass,
                evidence: vec!["read-1".into()],
                reason: "ok".into(),
            },
        ],
    };
    assert!(validate_sequence(&pass_without_exec_in_evidence, &missing_exec_evidence).is_err());
}
