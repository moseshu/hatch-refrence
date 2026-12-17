use super::*;
use crate::compaction::default_world_dir;
use std::sync::Arc;

#[test]
fn pipeline_run_passes_all_checks() {
    let w = CompactionWorld::load(&default_world_dir()).unwrap();
    let r = run_compaction_eval(&w, CpMode::Pipeline).unwrap();
    assert!(r.model_used_model, "pipeline must use the oracle model");
    assert_eq!((r.model_retained, r.model_total), (12, 13));
    assert_eq!((r.extractive_retained, r.extractive_total), (13, 13));
    assert!(
        r.extractive_ratio < 1.0,
        "extractive must compress below the source on this world, ratio {}",
        r.extractive_ratio
    );
    assert!(r.plan_ok, "{}", r.plan_detail);
    assert_eq!(r.passed(), r.checks.len(), "{}", r.render_markdown());
}

#[test]
fn model_failure_falls_back_to_extractive_and_is_flagged() {
    use hatch_llm::scripted::ScriptedModel;
    use hatch_llm::LlmError;
    let w = CompactionWorld::load(&default_world_dir()).unwrap();
    let bad = Router::single(Arc::new(ScriptedModel::new(
        "down",
        vec![Err(LlmError::permanent("down"))],
    )))
    .with_max_calls(1);
    let capture = crate::recording::Capture::default();
    capture.attach(&bad);
    let r = run_compaction_eval(&w, CpMode::Live { router: &bad }).unwrap();
    let dir = tempfile::tempdir().unwrap();
    capture.write(dir.path()).unwrap();
    let trace: Vec<crate::recording::Exchange> = serde_json::from_slice(
        &std::fs::read(dir.path().join("model-trace.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(capture.summarize(false).0.calls, 1);
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0].router_call_limit, Some(1));
    assert_eq!(trace[0].error.as_deref(), Some("down"));
    assert!(trace[0].response.is_none());
    assert!(!r.model_used_model, "failed model must fall back");
    assert_eq!(r.model_summary, r.extractive_summary);
    assert!(r.render_markdown().contains("未用到模型"));
    // The fallback is honest: it still passes the extractive bar.
    assert!(r.extractive_retained >= 6);
}
