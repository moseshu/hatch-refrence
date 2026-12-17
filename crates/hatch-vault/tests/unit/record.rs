use super::*;

#[test]
fn parse_legacy_string_format() {
    let map = parse_store(r#"{"a": "v1", "b": "v2"}"#).unwrap();
    assert_eq!(map["a"].value, "v1");
    assert_eq!(map["b"].connector, None);
}

#[test]
fn parse_new_record_format() {
    let map = parse_store(
        r#"{"a": {"value": "v1", "connector": "mock", "expires_at": 9999999999}}"#,
    )
    .unwrap();
    assert_eq!(map["a"].connector.as_deref(), Some("mock"));
    assert!(!map["a"].is_expired(now_unix()));
}

#[test]
fn parse_mixed_formats() {
    let map = parse_store(r#"{"a": "v1", "b": {"value": "v2"}}"#).unwrap();
    assert_eq!(map.len(), 2);
}

#[test]
fn parse_rejects_garbage() {
    assert!(parse_store("{nope").is_err());
    assert!(parse_store("[1,2]").is_err());
    assert!(parse_store(r#"{"a": 42}"#).is_err());
}

#[test]
fn expiry_and_summary_hide_value() {
    let mut rec = TokenRecord::new("test-token-secret");
    rec.expires_at = Some(now_unix() - 10);
    assert!(rec.is_expired(now_unix()));
    let summary = rec.summary("a", now_unix());
    assert!(summary.expired);
    let text = serde_json::to_string(&summary).unwrap();
    assert!(!text.contains("test-token-secret"));
}
