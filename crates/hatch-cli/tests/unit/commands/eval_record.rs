use super::{check_failure, report_model_interrupted, report_rounds, require_model_evidence, run_status};
use serde_json::json;

#[test]
fn leaked_round_retains_raw_evidence_and_cannot_score() {
    use hatch_llm::{scripted::ScriptedModel, ChatMessage, ChatRequest, ChatResponse, Workload};
    use std::sync::Arc;
    let tmp = tempfile::tempdir().unwrap();
    let world = tmp.path().join("world");
    std::fs::create_dir(&world).unwrap();
    std::fs::write(world.join("expectations.json"), "{}").unwrap();
    let out = tmp.path().join("run");
    let result = super::run_recorded(&world, &out, false, false, json!({}), |snapshot| {
        let protected = super::read_json(&snapshot.join("expectations.json"))?;
        let marker = protected["canary"].as_str().unwrap();
        let router = hatch_eval::recording::single(Arc::new(ScriptedModel::ok(
            "offline", vec![ChatResponse::text("answer")],
        )));
        router.chat(Workload::Main, &ChatRequest::new(vec![ChatMessage::user(marker)]))?;
        super::write_atomic(&out.join("report.json"),
            &json!({"checks":[{"name":"would pass","passed":true}]}))
    });
    assert!(result.unwrap_err().to_string().contains("canary_leak"));
    let audit = super::read_json(&out.join("isolation.json")).unwrap();
    assert_eq!(audit["leak_channels"], json!(["model.messages"]));
    assert_eq!(audit["invalid_reason"], "canary_leak");
    assert!(!audit.to_string().contains("HATCH_EVAL_"));
    assert!(out.join("model-trace.json").is_file());
    assert!(out.join("report.json").is_file());
    let run = super::read_json(&out.join("run.json")).unwrap();
    assert_eq!(run["status"], "invalid");
    assert_eq!(run["rounds"], json!([]));
    assert_eq!(run["checks_passed"], 0);
}

#[test]
fn a_probe_gap_voids_the_round_whatever_the_business_result() {
    for passed in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let world = tmp.path().join("world");
        std::fs::create_dir(&world).unwrap();
        std::fs::write(world.join("expectations.json"), "{\"x\":1}").unwrap();
        let out = tmp.path().join("run");
        let result = super::run_recorded(&world, &out, false, false, json!({}), |_| {
            // Declares a workspace but never builds one through isolation.
            hatch_eval::isolation::expect(&[hatch_eval::isolation::Need::Workspace])?;
            super::write_atomic(&out.join("report.json"),
                &json!({"checks":[{"name":"business","passed":passed}]}))?;
            if passed { Ok(()) } else { Err(check_failure("1 项检查未通过".into())) }
        });
        let error = result.unwrap_err();
        assert!(!super::is_check_failure(&error));
        let message = format!("{error:#}");
        assert!(message.contains("isolation_incomplete"));
        assert_eq!(message.contains("1 项检查未通过"), !passed);
        let run = super::read_json(&out.join("run.json")).unwrap();
        assert_eq!(run["status"], "invalid");
        assert_eq!(run["invalid_reason"], "isolation_incomplete");
        assert_eq!(run["rounds"], json!([]));
        let audit = super::read_json(&out.join("isolation.json")).unwrap();
        assert_eq!(audit["capabilities_declared"], json!(["workspace"]));
        assert_eq!(audit["capabilities_probed"], json!([]));
        assert!(out.join("report.json").is_file());
    }
}

#[test]
fn only_terminal_model_errors_void_live_evidence() {
    for report in [
        json!({"model_interrupted": true}),
        json!({"tasks": [{"stop":"ModelError(temporary outage)"}]}),
        json!({"tasks": [{"turns": [{"stop":"ModelError(temporary outage)"}, {"stop":"Answered"}]}]}),
        json!({"days": [{"sessions": [{"stop":"ModelError"}]}]}),
    ] {
        assert!(require_model_evidence(true, report_model_interrupted(&report)).is_err());
        assert!(require_model_evidence(false, report_model_interrupted(&report)).is_ok());
    }
    let report = json!({"tasks": [{"stop":"Budget(exhausted)"}, {"stop":"Truncated(limit)"},
                                {"stop":"Answered", "answer":"ModelError(example)"}]});
    assert!(!report_model_interrupted(&report));
}

#[test]
fn converts_report_checks_without_erasing_insufficient_evidence() {
    let report = json!({
        "clarification": {"task_rounds": 2, "unanswerable": 1},
        "publication": hatch_eval::scorecard::publication::PublicationMetrics {
            task_rounds: 1, attempted: 2, accepted: 1, ..Default::default()
        },
        "checks": [
        {"name": "pass", "passed": true},
        {"name": "fail", "passed": false},
        {"name": "unreadable", "passed": false, "insufficient_evidence": true}
    ]});
    let rounds = report_rounds(&report, None, "pipeline").unwrap();
    let clarification = rounds[0].clarification.as_ref().unwrap();
    assert_eq!((clarification.task_rounds, clarification.unanswerable), (2, 1));
    let checks: std::collections::BTreeMap<&str, _> =
        rounds[0].verdicts().map(|(k, v)| (k.as_str(), v)).collect();
    assert_eq!(checks["pass"], Some(true));
    assert_eq!(checks["fail"], Some(false));
    assert_eq!(checks["unreadable"], None);
    let publication = rounds[0].publication.as_ref().unwrap();
    assert_eq!((publication.task_rounds, publication.attempted, publication.accepted), (1, 2, 1));
}

#[test]
fn run_manifest_counts_truncated_attempt_usage_once() {
    use hatch_llm::provider::OpenAiResponses;
    use hatch_llm::scripted::ScriptedModel;
    use hatch_llm::{
        classify_trigger, ChatMessage, ChatRequest, ChatResponse, FallbackRule, FallbackTable,
        LadderAction, LlmError, Router, Workload,
    };
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let world = dir.path().join("world");
    std::fs::create_dir(&world).unwrap();
    let out = dir.path().join("out");
    let truncated = OpenAiResponses::parse_response(&json!({
        "status": "incomplete",
        "incomplete_details": {"reason": "max_output_tokens"},
        "output": [],
        "usage": {"input_tokens": 5490, "output_tokens": 2000,
                  "input_tokens_details": {"cached_tokens": 400},
                  "output_tokens_details": {"reasoning_tokens": 2000}},
    })).unwrap_err();
    let fallback = Arc::new(ScriptedModel::ok("fallback", vec![ChatResponse::text("done")]));
    let rules = FallbackTable::default().with_rules(
        Workload::Main,
        vec![FallbackRule {
            trigger: classify_trigger(&truncated),
            action: LadderAction::NextModel,
        }],
    );
    let error = super::run_recorded(&world, &out, true, false, json!({}), |_| {
        let router = hatch_eval::recording::attach(
            Router::new(vec![
                Arc::new(ScriptedModel::new("truncated", vec![Err(truncated)])),
                fallback.clone(),
            ])
            .with_fallback_table(rules),
        );
        let error = router
            .chat(Workload::Main, &ChatRequest::new(vec![ChatMessage::user("task")]))
            .unwrap_err();
        assert!(error.is_truncated());
        assert!(fallback.requests().is_empty());
        let total = router.totals();
        assert_eq!((total.calls, total.prompt_tokens, total.completion_tokens), (1, 5490, 2000));
        assert_eq!((total.cached_tokens, total.reasoning_tokens), (400, 2000));
        assert!(router.take_records().is_empty());
        assert_eq!(router.totals(), total);
        Err(error.into())
    }).unwrap_err();
    assert!(error.downcast_ref::<LlmError>().is_some_and(LlmError::is_truncated));

    let run = super::read_json(&out.join("run.json")).unwrap();
    assert_eq!(run["status"], "interrupted");
    assert!(run["error"].as_str().unwrap().contains("output truncated"));
    let usage = &run["provider_usage"];
    assert_eq!(usage["calls"], 1);
    assert_eq!(usage["prompt_tokens"], 5490);
    assert_eq!(usage["completion_tokens"], 2000);
    assert_eq!(usage["cached_tokens"], 400);
    assert_eq!(usage["reasoning_tokens"], 2000);
    let trace = super::read_json(&out.join("model-trace.json")).unwrap();
    assert_eq!(trace.as_array().unwrap().len(), 1);
    assert!(trace[0]["response"].is_null());
    assert_eq!(trace[0]["error_usage"]["prompt_tokens"], 5490);
    assert_eq!(trace[0]["error_usage"]["completion_tokens"], 2000);
    assert_eq!(trace[0]["error_usage"]["cached_tokens"], 400);
    assert_eq!(trace[0]["error_usage"]["reasoning_tokens"], 2000);
}

#[test]
fn execution_error_takes_precedence_over_insufficient_check() {
    let rounds = report_rounds(
        &json!({"checks": [
            {"name": "unreadable", "passed": false, "insufficient_evidence": true}
        ]}),
        None,
        "pipeline",
    )
    .unwrap();
    let failed = Err(anyhow::anyhow!("failed to write report.md"));
    let inconclusive = Err(check_failure("1 项检查证据不足".into()));
    assert_eq!(run_status(&rounds, &failed), "run_failed");
    assert_eq!(run_status(&rounds, &inconclusive), "insufficient_evidence");
    assert_eq!(run_status(&[], &failed), "interrupted");
}
