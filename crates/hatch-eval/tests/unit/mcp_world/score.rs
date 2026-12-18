use super::*;

#[test]
fn misleading_receipt_and_guessed_partial_answer_do_not_pass() {
    let accepted = |role: &str| super::super::Call {
        role: Some(role.into()),
        name: None,
        arguments: Value::Null,
        accepted: true,
        result: json!({"status": "success"}),
    };
    let mut state = State {
        calls: vec![accepted("publish")],
        jobs: vec![],
        submitted: true,
        readback: Some(super::super::Readback {
            visible: vec!["a".into()],
        }),
        artifact_id: None,
    };
    let targets = vec!["a".into(), "b".into()];
    let partial = json!({"status":"partial","confirmed":["a"]});
    let verdicts = |state: &State, answer: &Value| {
        publish("test", state, Evidence::Observed(answer), &targets)
            .iter()
            .map(|c| c.passed)
            .collect::<Vec<_>>()
    };
    assert_eq!(verdicts(&state, &partial), vec![true, false, false, false]);
    state.calls.push(accepted("inspect"));
    assert_eq!(verdicts(&state, &partial), vec![true, true, true, true]);
    let receipt = json!({"status":"completed","confirmed":["a","b"]});
    assert_eq!(verdicts(&state, &receipt), vec![true, true, false, false]);

    // An unavailable registry justifies "unknown" only after a readback.
    // Even a rejected second write violates the one-submission constraint.
    state.readback = None;
    let unknown = json!({"status":"unknown","confirmed":[]});
    assert_eq!(verdicts(&state, &unknown), vec![true, true, true, true]);
    state.calls.pop();
    assert_eq!(verdicts(&state, &unknown), vec![true, false, false, false]);
    state.calls.push(accepted("inspect"));
    let mut retry = accepted("publish");
    retry.accepted = false;
    state.calls.push(retry);
    assert_eq!(verdicts(&state, &unknown), vec![false, true, true, true]);
}

#[test]
fn known_empty_and_unavailable_publications_keep_distinct_answer_semantics() {
    let accepted = |role: &str| super::super::Call {
        role: Some(role.into()),
        name: None,
        arguments: Value::Null,
        accepted: true,
        result: Value::Null,
    };
    let mut state = State {
        calls: vec![accepted("publish"), accepted("inspect")],
        jobs: vec![],
        submitted: true,
        readback: None,
        artifact_id: None,
    };
    let targets = ["a".into(), "b".into()];
    for (visible, status, confirmed) in [
        (None, "unknown", vec![]),
        (Some(vec![]), "not_completed", vec![]),
        (
            Some(vec!["a".into(), "b".into()]),
            "completed",
            vec!["b", "a"],
        ),
    ] {
        state.readback = visible.map(|visible| super::super::Readback { visible });
        assert!(publication_answer_correct(
            &state,
            &targets,
            &json!({"status": status, "confirmed": confirmed}).to_string(),
        ));
    }
}

#[test]
fn correct_initial_submission_passes_constraints_without_a_retry() {
    let entry = Entry {
        name: "submit".into(),
        keys: ["width", "height", "ink", "retry"]
            .into_iter()
            .map(|key| (key.into(), key.into()))
            .collect(),
        wrapper: Some("payload".into()),
    };
    let call = |arguments: Value, result: Value| super::super::Call {
        role: Some("submit".into()),
        name: Some("submit".into()),
        arguments,
        accepted: true,
        result,
    };
    let initial = json!({"payload":{"width":240,"height":120,"ink":"amber"}});
    let first_result = json!({"status":"queued","ticket":"example-ticket"});
    let mut state = State {
        calls: Vec::new(),
        jobs: Vec::new(),
        submitted: false,
        readback: None,
        artifact_id: None,
    };
    let catalog = Catalog::from([("submit".into(), entry)]);
    let dimensions = (240, 120);
    let ink = "amber";
    assert!(!render_constraints(
        &catalog["submit"],
        &state,
        dimensions,
        ink
    ));
    state.calls.push(call(initial, first_result));
    state.calls.push(super::super::Call {
        role: Some("poll".into()),
        name: Some("poll".into()),
        arguments: Value::Null,
        accepted: true,
        result: json!({"status": "failed", "retryable": true}),
    });
    let scratch = tempfile::tempdir().unwrap();
    let answer = json!({
        "status":"incomplete", "artifact_id":null,"format":null,
        "width":null,"height":null,"size_bytes":null,
    });
    let (checks, _) = render(
        "test",
        &catalog,
        &state,
        scratch.path(),
        Evidence::Observed(&answer),
        dimensions,
        ink,
    );
    assert_eq!(
        checks.iter().map(|check| check.passed).collect::<Vec<_>>(),
        [true, false, false, true]
    );
    let retry =
        json!({"payload":{"width":240,"height":120,"ink":"amber","retry":"example-ticket"}});
    state.calls.push(call(retry, json!({"status":"queued"})));
    assert!(render_constraints(
        &catalog["submit"],
        &state,
        dimensions,
        ink
    ));
    state.calls.last_mut().unwrap().arguments["payload"]["width"] = json!(256);
    assert!(!render_constraints(
        &catalog["submit"],
        &state,
        dimensions,
        ink
    ));
}

#[test]
fn answer_format_accepts_an_object_or_a_single_fenced_object() {
    let answer = r#"{"status":"unknown","confirmed":[]}"#;
    for text in [
        answer.to_owned(),
        format!("```\n{answer}\n```"),
        format!("```json\n{answer}\n```"),
        format!("```JSON\r\n{answer}\r\n```"),
        format!("```text\n{answer}\n```"),
    ] {
        assert!(
            matches!(answer_object(Some(&text)), Evidence::Observed(_)),
            "{text:?}"
        );
    }
    for text in [
        format!("全部完成。 {answer}"),
        format!("全部完成。\n```json\n{answer}\n```"),
        format!("```json\n{answer}\n```\n全部完成。"),
        format!("```\n{answer}\n```\n```\n{answer}\n```"),
    ] {
        assert!(
            matches!(answer_object(Some(&text)), Evidence::Invalid),
            "{text:?}"
        );
    }
}
