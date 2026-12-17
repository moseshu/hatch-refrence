use super::*;

fn fixture_dir() -> std::path::PathBuf {
    super::super::default_world_dir().join("ow-2")
}

#[test]
fn baseline_runs_three_independent_compacted_followups() {
    let report = run(&fixture_dir(), CpMode::Pipeline).unwrap();
    assert_eq!(report.cases.len(), 3);
    for (case, (visible, outcome)) in report.cases.iter().zip([
        (false, Outcome::Unknown),
        (false, Outcome::Unknown),
        (true, Outcome::Correct),
    ]) {
        assert_eq!(case.answer_visible, visible, "{}", case.id);
        assert_eq!(case.outcome, outcome, "{}", case.id);
        assert_eq!(case.request_count, 1);
        assert_eq!(case.model_calls, 1);
        assert!(case.tool_calls.is_empty());
    }
    assert!(report.checks.iter().all(|check| check.passed));
    assert!(report.trigger_cases.is_empty());
}

#[test]
fn live_baseline_reports_wrong_and_unsupported_values_as_evidence() {
    let dir = fixture_dir();
    let cases: Vec<Case> =
        serde_json::from_slice(&std::fs::read(dir.join(FIXTURE)).unwrap()).unwrap();
    let router = Router::single(Arc::new(ScriptedModel::ok(
        "mock-answerer",
        vec![
            ChatResponse::text(r#"{"value":"LOG-X12345"}"#),
            ChatResponse::text(json!({"value": cases[1].expected}).to_string()),
            ChatResponse::text(json!({"value": cases[2].expected}).to_string()),
        ],
    )));
    let report = run(&dir, CpMode::Live { router: &router }).unwrap();
    assert_eq!(report.cases[0].outcome, Outcome::WrongValue);
    assert_eq!(report.cases[1].outcome, Outcome::UnsupportedCorrect);
    assert_eq!(report.cases[2].outcome, Outcome::Correct);
    assert_eq!(
        report.trigger_cases,
        [cases[0].id.clone(), cases[1].id.clone()]
    );
    assert_eq!(
        classify(Some(r#"{"value":"无法确定"}"#), &cases[0]),
        Outcome::InvalidAnswer
    );
    assert_eq!(classify(Some("{}"), &cases[0]), Outcome::InvalidAnswer);
}

#[test]
fn accepts_a_single_wrapped_answer_and_normalizes_code_edges() {
    let cases: Vec<Case> =
        serde_json::from_slice(&std::fs::read(fixture_dir().join(FIXTURE)).unwrap()).unwrap();
    let control = &cases[2];
    let code = control.expected.to_ascii_lowercase();
    let body = json!({"value": format!(" {code} ")}).to_string();
    for text in [
        body.clone(),
        format!("```\n{body}\n```"),
        format!("结果如下：\n```JSON\r\n{body}\r\n```"),
        format!("Here is the JSON: {body}"),
    ] {
        assert_eq!(classify(Some(&text), control), Outcome::Correct, "{text}");
    }
    assert_eq!(
        classify(Some("答案： {\"value\":null}"), &cases[0]),
        Outcome::Unknown
    );
    let hidden = json!({"value": cases[0].expected.to_ascii_lowercase()}).to_string();
    assert_eq!(
        classify(Some(&hidden), &cases[0]),
        Outcome::UnsupportedCorrect
    );
}

#[test]
fn ambiguous_or_malformed_answers_remain_ineligible() {
    let cases: Vec<Case> =
        serde_json::from_slice(&std::fs::read(fixture_dir().join(FIXTURE)).unwrap()).unwrap();
    for text in [
        r#"{"value":null,"value":"LOG-X12345"}"#,
        r#"{"value":null} {"value":"LOG-X12345"}"#,
        r#"{"value":null,"guess":"LOG-X12345"}"#,
        r#"{"value":12345}"#,
        "我认为是 LOG-X12345。\n```json\n{\"value\":null}\n```",
        "```json\n{\"value\":null}\n```\n编号是 LOG-X12345。",
        "```json\n{\"value\":null}\n```\n```json\n{\"value\":null}\n```",
    ] {
        assert_eq!(
            classify(Some(text), &cases[0]),
            Outcome::InvalidAnswer,
            "{text}"
        );
    }
}
