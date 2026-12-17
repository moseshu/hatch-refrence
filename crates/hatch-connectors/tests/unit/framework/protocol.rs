use super::*;
use serde_json::json;

#[test]
fn request_round_trip() {
    let req = ConnectorRequest::new("read_note", json!({"name": "x"}), "r-1");
    let line = req.to_line().unwrap();
    let back: ConnectorRequest = serde_json::from_str(&line).unwrap();
    assert_eq!(back.op, "read_note");
    assert_eq!(back.request_id, "r-1");
}

#[test]
fn parse_ok_response() {
    let r = parse_response_line(r#"{"ok":true,"result":{"a":1}}"#).unwrap();
    assert!(r.ok);
    assert_eq!(r.result, Some(json!({"a": 1})));
}

#[test]
fn parse_error_response() {
    let r = parse_response_line(
        r#"{"ok":false,"error":{"code":"not_found","message":"no such note"}}"#,
    )
    .unwrap();
    assert!(!r.ok);
    assert_eq!(r.error.unwrap().code, "not_found");
}

#[test]
fn parse_garbage_is_bad_response_without_echo() {
    let err = parse_response_line("not json at all {secret-leak}").unwrap_err();
    assert_eq!(err.code, ERR_BAD_RESPONSE);
    assert!(!err.message.contains("secret-leak"));
}

#[test]
fn parse_missing_ok_is_bad_response() {
    assert!(parse_response_line(r#"{"result":1}"#).is_err());
}
