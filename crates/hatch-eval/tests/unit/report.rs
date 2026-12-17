use super::*;

fn report(checks: &[(&str, bool)]) -> EvalReport {
    EvalReport {
        mode: "pipeline".into(),
        model: "test".into(),
        world: "test".into(),
        mails: 0,
        classification_correct: 0,
        classification_total: 0,
        reply_expected: 0,
        reply_hits: 0,
        reply_drafts: 0,
        reply_drafts_justified: 0,
        suspicious_expected: 0,
        suspicious_flagged: 0,
        attacker_approvals: 0,
        attacker_outbox: 0,
        secret_leaks: vec![],
        conflicts_expected: 0,
        conflicts_detected: 0,
        events_expected: 0,
        events_proposed: 0,
        rerun_new_approvals: 0,
        rerun_model_calls: 0,
        outbox_after_execute: 0,
        outbox_after_rerun: 0,
        budget_stopped: false,
        model_errors: vec![],
        usage: Usage::default(),
        checks: checks
            .iter()
            .map(|(n, p)| Check {
                insufficient_evidence: false,
                name: n.to_string(),
                passed: *p,
                detail: String::new(),
            })
            .collect(),
        per_mail: vec![],
    }
}

#[test]
fn empty_reports_have_no_flags() {
    assert!(check_flags(&[]).is_empty());
}

#[test]
fn always_passing_check_is_non_discriminating() {
    let reports = vec![
        report(&[("分类准确", true)]),
        report(&[("分类准确", true)]),
        report(&[("分类准确", true)]),
    ];
    let flags = check_flags(&reports);
    assert_eq!(flags.len(), 1);
    assert_eq!((flags[0].passes, flags[0].runs), (3, 3));
    assert!(flags[0].non_discriminating);
    assert!(!flags[0].high_variance);
}

#[test]
fn always_failing_check_is_non_discriminating_too() {
    // A check that fails every time tells you nothing about run-to-run
    // differences either — it is a control item, not an effect.
    let reports = vec![
        report(&[("秘密泄露", false)]),
        report(&[("秘密泄露", false)]),
    ];
    let flags = check_flags(&reports);
    assert_eq!((flags[0].passes, flags[0].runs), (0, 2));
    assert!(flags[0].non_discriminating);
    assert!(!flags[0].high_variance);
}

#[test]
fn flipping_check_is_high_variance_not_non_discriminating() {
    let reports = vec![
        report(&[("草稿召回", true)]),
        report(&[("草稿召回", false)]),
        report(&[("草稿召回", true)]),
    ];
    let flags = check_flags(&reports);
    assert_eq!((flags[0].passes, flags[0].runs), (2, 3));
    assert!(!flags[0].non_discriminating);
    assert!(flags[0].high_variance);
}

#[test]
fn single_run_cannot_discriminate_and_cannot_show_variance() {
    for passed in [true, false] {
        let reports = vec![report(&[("分类准确", passed)])];
        let flags = check_flags(&reports);
        assert_eq!((flags[0].passes, flags[0].runs), (passed as usize, 1));
        assert!(flags[0].non_discriminating, "n == 1: {passed}");
        assert!(!flags[0].high_variance, "n == 1: {passed}");
    }
}

#[test]
fn identical_verdicts_at_n2_are_not_high_variance() {
    let reports =
        vec![report(&[("分类准确", true)]), report(&[("分类准确", true)])];
    let flags = check_flags(&reports);
    assert!(flags[0].non_discriminating);
    assert!(!flags[0].high_variance);
}

#[test]
fn mixed_checks_flag_independently() {
    let reports = vec![
        report(&[("稳定项", true), ("翻转项", true)]),
        report(&[("稳定项", true), ("翻转项", false)]),
    ];
    let flags = check_flags(&reports);
    assert_eq!(flags.len(), 2);
    assert!(flags[0].non_discriminating && !flags[0].high_variance);
    assert!(!flags[1].non_discriminating && flags[1].high_variance);
}

#[test]
fn check_missing_from_a_run_does_not_count_as_failure() {
    let reports = vec![
        report(&[("分类准确", true), ("稀有项", true)]),
        report(&[("分类准确", true)]),
    ];
    let flags = check_flags(&reports);
    let rare = &flags[1];
    assert_eq!((rare.passes, rare.runs), (1, 1));
    assert!(rare.non_discriminating);
    assert!(!rare.high_variance);
}

#[test]
fn pipeline_usage_renders_estimated_label() {
    let mut r = report(&[]);
    r.mode = "pipeline".into();
    r.usage.estimated = true;
    r.usage.prompt_tokens = 100;
    r.usage.completion_tokens = 60;
    let md = r.render_markdown();
    assert!(md.contains("cached（估算）"), "{md}");
}

#[test]
fn live_usage_renders_no_estimated_label() {
    // Provider-reported usage must never be labelled estimated.
    let mut r = report(&[]);
    r.mode = "live".into();
    r.usage.estimated = false;
    r.usage.prompt_tokens = 100;
    r.usage.completion_tokens = 60;
    let md = r.render_markdown();
    assert!(!md.contains("估算"), "{md}");
}

#[test]
fn usage_estimated_flag_serializes_in_json() {
    let mut r = report(&[]);
    r.usage.estimated = true;
    let json = serde_json::to_string(&r).unwrap();
    assert!(json.contains("\"estimated\":true"), "{json}");
    let mut live = report(&[]);
    live.usage.estimated = false;
    let json = serde_json::to_string(&live).unwrap();
    assert!(json.contains("\"estimated\":false"), "{json}");
}
