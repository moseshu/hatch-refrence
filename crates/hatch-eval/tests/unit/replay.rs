use super::*;
use crate::recording::Response;
use hatch_llm::{ChatMessage, Usage};

fn exchange(messages: Vec<Value>) -> Exchange {
    Exchange {
        router_id: 1,
        router_call_limit: None,
        workload: "main".into(),
        model: "script".into(),
        contexts: vec![],
        messages,
        tools: vec![],
        settings: Value::Null,
        response: Some(Response {
            content: Some("done".into()),
            tool_calls: vec![],
            usage: Usage::default(),
        }),
        error: None,
        error_usage: None,
        redacted_response: false,
    }
}

#[test]
fn stops_replaying_when_the_scripted_branch_changes() {
    let tape = Tape::new(vec![exchange(vec![json!({"role":"user","text":"first"})])]).unwrap();
    let next = ChatRequest::new(vec![ChatMessage::user("different task")]);
    assert!(tape.model.chat(&next).is_err());
    assert_eq!(tape.divergence(), Some(0));
}

#[test]
fn matches_a_live_user_message_against_its_redacted_recording() {
    // A shared separator can cause the redactor to find another match on a
    // second pass, so use the same single-pass representation as the trace.
    let prompt = "本次记录编号：4111111111111111 4111111111111111。";
    let recorded = hatch_core::secrets::redact(prompt);
    assert_ne!(recorded, prompt);
    let tape = Tape::new(vec![exchange(vec![json!({"role":"user","text":recorded})])]).unwrap();
    let request = ChatRequest::new(vec![ChatMessage::user(prompt)]);
    assert!(tape.model.chat(&request).is_ok());
    assert_eq!(tape.divergence(), None);
}

#[test]
fn identifies_a_planted_readback_difference_before_the_final_state() {
    let left = [exchange(vec![json!({"role":"tool","text":"original"})])];
    let right = [exchange(vec![json!({"role":"tool","text":"changed"})])];
    let report = json!({"checks":[]});
    let dir = Path::new(".");
    for _ in 0..2 {
        assert_eq!(
            compare((dir, &left, &report), (dir, &right, &report), None).unwrap(),
            Some(Difference {
                stage: "readback",
                request: Some(1)
            }),
        );
    }
}

#[test]
fn approval_reports_ignore_order_but_keep_content_and_multiplicity() {
    let baseline = json!({
        "tasks": [{
            "id": "fresh-value",
            "approvals": [
                {"kind": "fetch_url", "title": "Read source", "status": "executed"},
                {"kind": "write_file", "title": "Write report", "status": "executed"}
            ]
        }]
    });
    let mut candidate = baseline.clone();
    candidate["tasks"][0]["approvals"]
        .as_array_mut()
        .unwrap()
        .reverse();
    let dir = Path::new(".");
    let difference = |candidate: &Value| {
        compare((dir, &[], &baseline), (dir, &[], candidate), None).unwrap()
    };
    assert_eq!(difference(&candidate), None);

    let approval_difference = Some(Difference {
        stage: "approval",
        request: None,
    });
    for (field, value) in [
        ("kind", "replace_file"),
        ("title", "Write another report"),
        ("status", "rejected"),
    ] {
        let mut changed = candidate.clone();
        changed["tasks"][0]["approvals"][0][field] = json!(value);
        assert_eq!(difference(&changed), approval_difference, "{field}");
    }
    let entries = candidate["tasks"][0]["approvals"].as_array_mut().unwrap();
    entries.push(entries[0].clone());
    assert_eq!(difference(&candidate), approval_difference);
}
