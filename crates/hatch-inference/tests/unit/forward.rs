use super::*;

#[test]
fn retryable_statuses_and_backoff() {
    assert!(is_retryable_status(429));
    assert!(is_retryable_status(500));
    assert!(is_retryable_status(503));
    assert!(!is_retryable_status(200));
    assert!(!is_retryable_status(400));
    assert!(!is_retryable_status(401));
    assert!(!is_retryable_status(403));
    assert!(!is_retryable_status(404));
    assert_eq!(backoff_ms(500, 0), 500);
    assert_eq!(backoff_ms(500, 1), 1000);
    assert_eq!(backoff_ms(500, 2), 2000);
    assert_eq!(backoff_ms(500, 10), 8000);
    assert_eq!(status_of("HTTP 429: slow down"), Some(429));
    assert_eq!(status_of("transport: reset"), None);
}
