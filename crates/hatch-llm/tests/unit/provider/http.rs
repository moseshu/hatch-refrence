use super::*;
use crate::LlmErrorKind;

#[test]
fn retry_after_delta_seconds_and_http_date() {
    let now = "2026-12-11T12:00:00Z".parse().unwrap();
    for (header, seconds) in [
        ("1", 1),
        (" 30 ", 30),
        ("Fri, 11 Dec 2026 12:00:05 GMT", 5),
        ("Fri, 11 Dec 2026 11:59:55 GMT", 0),
        ("99999999999999999999999999", u64::MAX),
    ] {
        assert_eq!(retry_after(header, now), Some(Duration::from_secs(seconds)), "{header}");
    }
    assert_eq!(retry_after("soon", now), None);
}

#[test]
fn provider_http_error_classification() {
    use LlmErrorKind::*;
    let limit = r#"{"error":{"code":"context_length_exceeded"}}"#;
    let delay = Duration::from_secs(120);
    for (status, body, retry_after, kind) in [
        (429, "rate limit", Some(delay), RateLimited(delay)),
        (429, "rate limit", None, Transient),
        (503, "unavailable", None, Transient),
        (400, limit, None, ContextOverflow),
        (400, r#"{"error":{"message":"prompt is too long: 234 tokens"}}"#, None, ContextOverflow),
        (422, r#"{"message":"Input token count (500) exceeds the maximum (400)"}"#, None, ContextOverflow),
        (400, "unsupported parameter", None, Permanent),
        (413, "request body too large", None, Permanent),
        (401, limit, None, Permanent),
    ] {
        assert_eq!(status_error(status, body, retry_after).kind, kind, "HTTP {status}: {body}");
    }
}
