use super::*;

fn report(mode: &str) -> SchedulerReport {
    SchedulerReport {
        mode: mode.into(),
        model: "oracle".into(),
        world: "test".into(),
        timezone: "Asia/Shanghai".into(),
        checks: vec![],
        notes: vec![],
        brief: BriefOutcome::default(),
        outbound: OutboundOutcome::default(),
    }
}

#[test]
fn pipeline_usage_renders_estimated_label() {
    let md = report("pipeline").render_markdown();
    assert!(md.contains("tokens prompt / completion（估算）"), "{md}");
}

#[test]
fn live_usage_renders_no_estimated_label() {
    let md = report("live").render_markdown();
    assert!(!md.contains("估算"), "{md}");
}
