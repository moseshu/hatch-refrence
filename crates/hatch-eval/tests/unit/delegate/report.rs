use super::*;

fn report(estimated: bool) -> DelegateReport {
    DelegateReport {
        mode: "pipeline".into(),
        model: "oracle".into(),
        world: "test".into(),
        sandbox: "none".into(),
        max_depth: 2,
        tasks: vec![],
        checks: vec![],
        model_errors: vec![],
        usage: Usage { estimated, ..Default::default() },
    }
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
