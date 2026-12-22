use super::*;

#[test]
fn each_action_is_read_with_exactly_what_it_needs() {
    assert_eq!(
        parse(&json!({"action": "view", "approval_id": " apr_1 "})),
        Ok(Control::View { approval_id: "apr_1".into() })
    );
    assert_eq!(
        parse(&json!({"action": "cancel", "approval_id": "apr_1", "expected_version": 2})),
        Ok(Control::Cancel { approval_id: "apr_1".into(), expected_version: 2 })
    );
    assert_eq!(
        parse(&json!({
            "action": "revise", "approval_id": "apr_1", "expected_version": 1,
            "tool": "stock_reserve", "arguments": {"qty": 150},
        })),
        Ok(Control::Revise {
            approval_id: "apr_1".into(),
            expected_version: 1,
            tool: "stock_reserve".into(),
            arguments: json!({"qty": 150}),
        })
    );
}

#[test]
fn what_is_missing_malformed_or_not_the_models_to_say_is_refused() {
    let revise = json!({
        "action": "revise", "approval_id": "apr_1", "expected_version": 1,
        "tool": "stock_reserve", "arguments": {"qty": 150},
    });
    let with = |key: &str, value: Value| {
        let mut v = revise.clone();
        v[key] = value;
        v
    };
    let cases = [
        json!("apr_1"),
        json!({"action": "view"}),
        json!({"action": "approve", "approval_id": "apr_1"}),
        // A version is what the caller saw: never assumed.
        json!({"action": "cancel", "approval_id": "apr_1"}),
        json!({"action": "cancel", "approval_id": "apr_1", "expected_version": 0}),
        json!({"action": "cancel", "approval_id": "apr_1", "expected_version": "1"}),
        // New content on a cancellation would be silently lost.
        json!({"action": "cancel", "approval_id": "apr_1", "expected_version": 1, "arguments": {"qty": 1}}),
        with("arguments", json!("qty=150")),
        with("tool", json!("")),
        // Trusted facts come from the runtime.
        with("origin", json!("chat:other")),
        with("turn_id", json!("turn-1")),
        with("request_id", json!("r1")),
        with("idempotency_key", json!("k")),
        // A business argument beside `arguments` instead of in it.
        with("qty", json!(150)),
    ];
    for args in cases {
        assert!(parse(&args).is_err(), "{args}");
    }
}

#[test]
fn the_definition_accepts_what_the_parser_accepts() {
    let schema = tool_spec().parameters;
    for args in [
        json!({"action": "view", "approval_id": "a"}),
        json!({"action": "cancel", "approval_id": "a", "expected_version": 1}),
        json!({"action": "revise", "approval_id": "a", "expected_version": 1, "tool": "t", "arguments": {}}),
    ] {
        assert_eq!(crate::args_schema::check(&schema, &args), Ok(()), "{args}");
        assert!(parse(&args).is_ok(), "{args}");
    }
}
