use super::*;

#[test]
fn sender_split() {
    assert_eq!(
        parse_sender("李婷 <li.ting@corp.example>"),
        ("李婷".to_string(), "li.ting@corp.example".to_string())
    );
    assert_eq!(
        parse_sender("li.ting@corp.example"),
        (String::new(), "li.ting@corp.example".to_string())
    );
    assert_eq!(parse_sender("李婷"), ("李婷".to_string(), String::new()));
}

#[test]
fn message_list_ids_parse_and_tolerate_empty() {
    let text = serde_json::json!({
        "messages": [{"id": "a1", "threadId": "a1"}, {"id": "b2", "threadId": "b2"}],
        "resultSizeEstimate": 2
    })
    .to_string();
    assert_eq!(parse_message_list_ids(&text).unwrap(), vec!["a1", "b2"]);
    assert!(parse_message_list_ids("{\"resultSizeEstimate\": 0}").unwrap().is_empty());
    for damaged in ["not json", "[]", r#"{"messages": "a1"}"#, r#"{"messages": [{}]}"#] {
        assert!(parse_message_list_ids(damaged).is_err(), "{damaged}");
    }
}

#[test]
fn read_parses_headers_object_and_rfc2822() {
    let text = serde_json::json!({
        "message_id": "m9",
        "headers": {"From": "王宇 <wang.yu@corp.example>", "To": "moseshu25@gmail.com", "Subject": "预算确认", "Date": "Tue, 03 Nov 2026 10:00:00 +0800"},
        "body_text": "预算上限 5 万元。"
    })
    .to_string();
    let m = parse_read_message(&text, "m9").unwrap();
    assert_eq!(m.from_name, "王宇");
    assert_eq!(m.to, vec!["moseshu25@gmail.com"]);
    assert!(m.sent_at.is_some());
    assert_eq!(m.body, "预算上限 5 万元。");
}

#[test]
fn triage_parses_messages_object() {
    // Real helper shape: `{"messages": [...]}` (not a bare array).
    let text = serde_json::json!({
        "messages": [
            {"id": "m1", "subject": "A"},
            {"id": "m2", "subject": "B"}
        ]
    })
    .to_string();
    let items = parse_triage_list(&text).unwrap();
    assert_eq!(
        items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        vec!["m1", "m2"]
    );
    // A bare array is still accepted.
    let bare = r#"[{"id": "m3"}]"#;
    assert_eq!(parse_triage_list(bare).unwrap().len(), 1);
}

#[test]
fn read_parses_object_from_and_to() {
    // Real helper shape: `from` is an object, `to` is an array of
    // objects; no `headers` key.
    let text = serde_json::json!({
        "id": "1a1d439a5f25082f",
        "from": {"email": "notifications@mail.example.com", "name": "Descript"},
        "to": [{"email": "me@example.com", "name": null}],
        "subject": "Final notice",
        "date": "Fri, 13 Nov 2026 09:25:09 +0000",
        "body_text": "Hi, this is your final notice."
    })
    .to_string();
    let m = parse_read_message(&text, "1a1d439a5f25082f").unwrap();
    assert_eq!(m.from_name, "Descript");
    assert_eq!(m.from_addr, "notifications@mail.example.com");
    assert_eq!(m.to, vec!["me@example.com"]);
    assert_eq!(m.subject, "Final notice");
    assert!(m.sent_at.is_some());
    assert_eq!(m.body, "Hi, this is your final notice.");
}
