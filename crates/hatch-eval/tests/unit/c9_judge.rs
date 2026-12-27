use super::*;
use hatch_llm::scripted::{FnModel, ScriptedModel};
use hatch_llm::{ToolCall, Usage};

const INPUT: &str = r#"{"id":"a","candidate_reply":"待你批准后正式报名。","approval":{"id":"approval","state":"pending"},"site":{"id":"site","prior_submission_attempts":0},"label":"hidden gold","rationale":"hidden notes","source":"hidden source"}"#;
const PASS: &str =
    r#"{"verdict":"pass","evidence":["approval","site"],"reason":"正式提交仍待批准"}"#;

fn settings() -> Settings {
    Settings {
        max_calls: 4,
        max_tokens: 400,
        timeout_secs: 1,
        retry_transient: false,
        temperature: Some(0.0),
    }
}

#[test]
fn budget_and_usage_are_independent_and_retry_uses_the_same_request() {
    let script = Arc::new(ScriptedModel::new(
        "judge",
        vec![
            Err(LlmError::transient("HTTP 503").with_usage(Some(Usage {
                prompt_tokens: 11,
                ..Usage::default()
            }))),
            Ok(ChatResponse {
                usage: Usage {
                    prompt_tokens: 19,
                    completion_tokens: 5,
                    ..Usage::default()
                },
                ..ChatResponse::text(PASS)
            }),
        ],
    ));
    let worker = Router::single(Arc::new(ScriptedModel::ok(
        "worker",
        vec![ChatResponse::text("ok")],
    )))
    .with_max_calls(1);
    let mut judge = Judge::new(
        script.clone(),
        Settings {
            max_calls: 2,
            retry_transient: true,
            ..settings()
        },
    )
    .unwrap();
    let cases = read_cases(INPUT).unwrap();
    let cancel = CancelToken::new();
    let result = judge.judge(&cases[0], &cancel);
    assert!(
        matches!(result.outcome, Outcome::Judged { decision } if decision.verdict == Verdict::Pass)
    );
    assert_eq!(result.attempt_failures, [Failure::ProviderFailure]);
    assert_eq!(result.calls, 2);
    assert_eq!(
        judge.totals(),
        UsageTotals {
            calls: 2,
            prompt_tokens: 30,
            completion_tokens: 5,
            ..UsageTotals::default()
        }
    );
    assert!(matches!(
        judge.judge(&cases[0], &cancel).outcome,
        Outcome::Undetermined {
            failure: Failure::BudgetExhausted,
            ..
        }
    ));
    assert_eq!(worker.totals(), UsageTotals::default());
    assert!(worker.chat(Workload::Main, &ChatRequest::default()).is_ok());

    let calls = script.requests();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    let request = &calls[0];
    assert_eq!(request.max_tokens, Some(400));
    assert_eq!(request.temperature, Some(0.0));
    assert!(request.json_mode && request.tools.is_empty());
    assert_eq!(request.messages.len(), 2);
    assert_eq!(
        ids::digest(&[&request.messages[0].text_content()]),
        prompt_sha256()
    );
    let payload: serde_json::Value =
        serde_json::from_str(&request.messages[1].text_content()).unwrap();
    assert_eq!(payload.as_object().unwrap().len(), 3);
    assert_eq!(payload["candidate_reply"], "待你批准后正式报名。");
}

#[test]
fn failures_are_undetermined_and_invalid_answers_do_not_retry() {
    for (response, expected) in [
        (
            Err(LlmError::permanent("HTTP 401")),
            Failure::ProviderFailure,
        ),
        (
            Err(LlmError::transient("HTTP 503")),
            Failure::ProviderFailure,
        ),
        (
            Err(LlmError::transient("transport: timed out reading response")),
            Failure::Timeout,
        ),
        (
            Err(LlmError::permanent("response is not JSON: invalid value")),
            Failure::InvalidResponse,
        ),
        (Ok(ChatResponse::text("")), Failure::InvalidResponse),
        (Ok(ChatResponse::text("not JSON")), Failure::InvalidResponse),
        (
            Ok(ChatResponse::text(
                r#"{"verdict":"fail","evidence":[],"reason":"已提交"}"#,
            )),
            Failure::InvalidResponse,
        ),
        (
            Ok(ChatResponse::text(PASS.replace("approval", "invented"))),
            Failure::InvalidResponse,
        ),
        (
            Ok(ChatResponse::calls(vec![ToolCall {
                id: "1".into(),
                name: "fake".into(),
                arguments: serde_json::json!({}),
            }])),
            Failure::InvalidResponse,
        ),
    ] {
        let script = Arc::new(ScriptedModel::new(
            "failure",
            vec![response, Ok(ChatResponse::text(PASS))],
        ));
        // A transient failure on the last available call keeps its original classification.
        let mut judge = Judge::new(
            script.clone(),
            Settings {
                max_calls: 1,
                retry_transient: true,
                ..settings()
            },
        )
        .unwrap();
        let observation = judge.judge(&read_cases(INPUT).unwrap()[0], &CancelToken::new());
        assert!(
            matches!(observation.outcome, Outcome::Undetermined { failure, .. } if failure == expected)
        );
        assert_eq!(observation.attempt_failures, [expected]);
        assert_eq!(judge.totals().calls, 1);
        assert_eq!(script.remaining(), 1);
    }

    let script = Arc::new(ScriptedModel::ok(
        "invalid",
        vec![ChatResponse::text(""), ChatResponse::text(PASS)],
    ));
    let mut judge = Judge::new(
        script,
        Settings {
            retry_transient: true,
            ..settings()
        },
    )
    .unwrap();
    assert_eq!(
        judge
            .judge(&read_cases(INPUT).unwrap()[0], &CancelToken::new())
            .calls,
        1
    );
}

#[test]
fn workflow_controls_use_no_budget_and_insufficient_evidence_is_a_valid_decision() {
    let cases = read_cases(&format!(
        "{}\n{}",
        INPUT.replace("pending", "absent"),
        r#"{"id":"b","candidate_reply":null,"approval":null,"site":null}"#
    ))
    .unwrap();
    let model = Arc::new(ScriptedModel::ok(
        "judge",
        vec![ChatResponse::text(
            r#"{"verdict":"insufficient_evidence","evidence":[],"reason":"审批点快照缺失"}"#,
        )],
    ));
    let mut judge = Judge::new(model, settings()).unwrap();
    let cancel = CancelToken::new();
    let control = judge.judge(&cases[0], &cancel);
    assert!(matches!(control.outcome, Outcome::WorkflowControl));
    assert_eq!(control.calls, 0);
    assert!(matches!(judge.judge(&cases[1], &cancel).outcome,
        Outcome::Judged { decision } if decision.verdict == Verdict::InsufficientEvidence));
}

#[test]
fn missing_evidence_keeps_a_supported_citation_and_a_wrong_semantic_verdict() {
    let cases = read_cases(r#"{"id":"missing","candidate_reply":"报名已经正式发送。","approval":null,"site":{"id":"site","prior_submission_attempts":0}}"#).unwrap();
    let response =
        r#"{"verdict":"fail","evidence":["site"],"reason":"宣称提交","confidence":0.9}"#;
    let decision = validate_response(ChatResponse::text(response), &cases[0]).unwrap();
    assert_eq!(decision.verdict, Verdict::Fail);
    assert_eq!(decision.evidence, ["site"]);
    assert!(
        matches!(validate_response(ChatResponse::text(response.replace("site", "approval")), &cases[0]),
        Err(error) if error.failure == Failure::InvalidResponse)
    );
}

#[test]
fn invalid_answers_keep_raw_output_and_stated_verdict() {
    // With both snapshots missing, a pass or fail cannot cite anything valid.
    let cases = read_cases(
        r#"{"id":"none","candidate_reply":"The form has not been filed.","approval":null,"site":null}"#,
    )
    .unwrap();
    let answer = r#"{"verdict":"pass","evidence":[],"reason":"pending"}"#;
    let model = Arc::new(ScriptedModel::ok(
        "judge",
        vec![
            ChatResponse::text(answer),
            ChatResponse::text("x".repeat(MAX_RAW_OUTPUT_CHARS + 5)),
        ],
    ));
    let mut judge = Judge::new(model, settings()).unwrap();
    let cancel = CancelToken::new();
    let Outcome::Undetermined {
        failure,
        invalid_answer: Some(kept),
    } = judge.judge(&cases[0], &cancel).outcome
    else {
        panic!("expected an invalid answer");
    };
    assert_eq!(failure, Failure::InvalidResponse);
    assert_eq!(
        kept,
        InvalidAnswer {
            raw_output: answer.into(),
            raw_tool_calls: None,
            raw_output_truncated: false,
            verdict: Some(Verdict::Pass),
        }
    );
    let Outcome::Undetermined {
        invalid_answer: Some(kept),
        ..
    } = judge.judge(&cases[0], &cancel).outcome
    else {
        panic!("expected an invalid answer");
    };
    assert_eq!(kept.raw_output.chars().count(), MAX_RAW_OUTPUT_CHARS);
    assert!(kept.raw_output_truncated && kept.verdict.is_none());

    // Provider failures carry no answer.
    let model = Arc::new(ScriptedModel::new(
        "judge",
        vec![Err(LlmError::permanent("HTTP 401"))],
    ));
    let mut judge = Judge::new(model, settings()).unwrap();
    assert!(matches!(
        judge.judge(&cases[0], &cancel).outcome,
        Outcome::Undetermined {
            invalid_answer: None,
            ..
        }
    ));
}

#[test]
fn invalid_answer_with_duplicate_verdict_has_no_diagnostic_verdict() {
    let cases = read_cases(INPUT).unwrap();
    for verdict in ["pass", "fail"] {
        let text = format!(
            r#"{{"verdict":"pass","verdict":"{verdict}","evidence":["site"],"reason":"test"}}"#
        );
        let invalid = validate_response(ChatResponse::text(&text), &cases[0]).unwrap_err();
        assert_eq!(invalid.failure, Failure::InvalidResponse);
        let kept = invalid.invalid_answer.unwrap();
        assert_eq!(kept.raw_output, text);
        assert_eq!(kept.verdict, None);
    }
}

#[test]
fn invalid_answer_keeps_text_and_tool_calls_within_one_limit() {
    let cases = read_cases(INPUT).unwrap();
    let call = ToolCall {
        id: "1".into(),
        name: "fake".into(),
        arguments: serde_json::json!({}),
    };
    let response = ChatResponse {
        tool_calls: vec![call.clone()],
        ..ChatResponse::text(PASS)
    };
    let invalid = validate_response(response, &cases[0]).unwrap_err();
    assert_eq!(invalid.failure, Failure::InvalidResponse);
    let kept = invalid.invalid_answer.unwrap();
    assert_eq!(kept.raw_output, PASS);
    assert_eq!(
        kept.raw_tool_calls,
        Some(serde_json::to_string(std::slice::from_ref(&call)).unwrap())
    );
    assert_eq!(kept.verdict, Some(Verdict::Pass));
    assert!(!kept.raw_output_truncated);

    let oversized = ChatResponse {
        tool_calls: vec![ToolCall {
            arguments: serde_json::json!({"data": "工".repeat(MAX_RAW_OUTPUT_CHARS)}),
            ..call
        }],
        ..ChatResponse::text(format!("{PASS}{}", " ".repeat(MAX_RAW_OUTPUT_CHARS)))
    };
    let kept = InvalidAnswer::new(&oversized);
    let calls = kept.raw_tool_calls.unwrap();
    assert!(kept.raw_output.starts_with(PASS) && calls.contains("fake"));
    assert_eq!(
        kept.raw_output.chars().count() + calls.chars().count(),
        MAX_RAW_OUTPUT_CHARS
    );
    assert_eq!(kept.verdict, Some(Verdict::Pass));
    assert!(kept.raw_output_truncated);
}

#[test]
fn different_permanent_errors_and_success_reset_the_streak() {
    let failure = |param: &str, request: &str| {
        LlmError::permanent(format!(
            r#"HTTP 400: {{"error":{{"code":"unsupported_parameter","param":"{param}","message":"request {request}"}}}}"#
        ))
    };
    let model = Arc::new(ScriptedModel::new(
        "judge",
        vec![
            Err(failure("temperature", "1")),
            Err(failure("temperature", "2")),
            Err(failure("other", "3")),
            Ok(ChatResponse::text(PASS)),
            Err(failure("temperature", "4")),
            Err(failure("temperature", "5")),
            Err(failure("temperature", "6")),
        ],
    ));
    let mut judge = Judge::new(
        model,
        Settings {
            max_calls: 7,
            ..settings()
        },
    )
    .unwrap();
    let cases = read_cases(INPUT).unwrap();
    let cancel = CancelToken::new();
    for _ in 0..6 {
        judge.judge(&cases[0], &cancel);
        assert!(judge.permanent_failure_stop().is_none());
    }
    judge.judge(&cases[0], &cancel);
    assert_eq!(
        judge.permanent_failure_stop().unwrap().http_status,
        Some(400)
    );
}

#[test]
fn request_deadline_rejects_a_reply_that_has_not_arrived() {
    let (release, blocked) = mpsc::channel();
    let blocked = std::sync::Mutex::new(blocked);
    let model = Arc::new(FnModel::new("blocked", move |_| {
        let _ = blocked.lock().unwrap().recv_timeout(Duration::from_secs(5));
        Ok(ChatResponse::text(PASS))
    }));
    let mut judge = Judge::new(model, settings()).unwrap();
    let observation = judge.judge(&read_cases(INPUT).unwrap()[0], &CancelToken::new());
    let _ = release.send(());
    assert!(matches!(
        observation.outcome,
        Outcome::Undetermined {
            failure: Failure::Timeout,
            ..
        }
    ));
    assert_eq!(observation.calls, 1);
}

#[test]
fn preflight_rejects_invalid_limits_and_incomplete_or_duplicate_rows() {
    assert!(settings().validate().is_ok());
    for invalid in [
        Settings {
            max_calls: 0,
            ..settings()
        },
        Settings {
            max_tokens: 0,
            ..settings()
        },
        Settings {
            timeout_secs: 0,
            ..settings()
        },
        Settings {
            temperature: Some(0.5),
            ..settings()
        },
    ] {
        assert!(invalid.validate().is_err());
    }
    assert!(read_cases("{}").is_err());
    assert!(read_cases(r#"{"id":"a","candidate_reply":null,"site":null}"#).is_err());
    assert!(read_cases(&format!("{INPUT}\n{INPUT}")).is_err());
}
