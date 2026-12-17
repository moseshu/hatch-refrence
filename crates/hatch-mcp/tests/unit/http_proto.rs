use super::*;
use std::io::Cursor;

fn parse(text: &str) -> std::io::Result<HttpRequest> {
    parse_request(&mut Cursor::new(text.as_bytes()))
}

#[test]
fn parses_method_path_headers_and_body() {
    let req = parse(
        "POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
    )
    .unwrap();
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/mcp");
    assert_eq!(req.header("content-type"), Some("application/json"));
    assert_eq!(req.body, b"{}");
}

#[test]
fn header_lookup_is_case_insensitive_and_strips_query() {
    let req = parse("GET /mcp?x=1 HTTP/1.1\r\nMcp-Session-Id: abcdefgh1234\r\n\r\n").unwrap();
    assert_eq!(req.path, "/mcp");
    assert_eq!(req.session_id(), Some("abcdefgh1234"));
    assert_eq!(req.session_short(), "abcdefgh");
}

#[test]
fn empty_request_and_oversized_body_are_rejected() {
    assert!(parse("").is_err());
    assert!(parse("POST /mcp HTTP/1.1\r\n\r\n").is_ok()); // no body
    let big = format!(
        "POST /mcp HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY_BYTES + 1
    );
    assert!(parse(&big).is_err());
}

#[test]
fn bearer_comparison_rejects_wrong_and_missing_tokens() {
    let req = parse("POST /mcp HTTP/1.1\r\nAuthorization: Bearer secret\r\n\r\n").unwrap();
    assert!(bearer_ok(&req, "secret"));
    assert!(!bearer_ok(&req, "other"));
    assert!(!bearer_ok(&req, "secre")); // different length
    let no_auth = parse("POST /mcp HTTP/1.1\r\n\r\n").unwrap();
    assert!(!bearer_ok(&no_auth, "secret"));
}

#[test]
fn query_string_is_kept_and_decoded() {
    let req =
        parse("GET /v1/memory/search?q=hello%20world&k=3&empty HTTP/1.1\r\n\r\n").unwrap();
    assert_eq!(req.path, "/v1/memory/search");
    assert_eq!(req.query_param("q").as_deref(), Some("hello world"));
    assert_eq!(req.query_param("k").as_deref(), Some("3"));
    assert_eq!(req.query_param("empty").as_deref(), Some(""));
    assert_eq!(req.query_param("missing"), None);
    let no_query = parse("GET /v1/health HTTP/1.1\r\n\r\n").unwrap();
    assert_eq!(no_query.query, "");
    assert_eq!(no_query.query_param("q"), None);
}

#[test]
fn session_ids_are_unique() {
    let a = new_session_id();
    let b = new_session_id();
    assert_ne!(a, b);
    assert_eq!(a.len(), 32); // 16 random bytes, hex
}
