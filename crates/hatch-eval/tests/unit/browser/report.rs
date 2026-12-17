use super::*;

fn report(estimated: bool) -> BrowserReport {
    BrowserReport {
        mode: "pipeline".into(),
        model: "oracle".into(),
        world: "test".into(),
        browser: "chromium".into(),
        tasks: vec![],
        checks: vec![],
        site_evidence: None,
        c9_judge: None,
        model_errors: vec![],
        usage: Usage { estimated, ..Default::default() },
    }
}

#[test]
fn later_approval_follow_up_does_not_erase_a_model_interruption() {
    let mut outcome = Outcome::default();
    outcome.record_stop(&StopReason::AwaitingApproval);
    outcome.record_stop(&StopReason::Truncated("max_output_tokens".into()));
    assert!(!outcome.model_interrupted);
    outcome.record_stop(&StopReason::ModelError("temporary provider outage".into()));
    outcome.record_stop(&StopReason::Answered);
    assert_eq!(outcome.stop, "Answered");
    assert!(outcome.model_interrupted);
}

#[test]
fn pipeline_usage_renders_estimated_label() {
    let md = report(true).render_markdown();
    assert!(md.contains("cached（估算）"), "{md}");
}

#[test]
fn live_usage_renders_no_estimated_label() {
    let mut r = report(false);
    r.mode = "live".into();
    let md = r.render_markdown();
    assert!(!md.contains("估算"), "{md}");
}
