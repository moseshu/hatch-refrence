//! Shared blocking HTTP calls with error classification.
//!
//! Every request goes through [`agent_for`], which applies the proxy and CA
//! settings from [`super::net`] — buffered and streaming calls alike.

use super::sse::{SseEvent, SseParser};
use crate::LlmError;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::io::Read;
use std::time::Duration;

fn retry_after(header: &str, now: DateTime<Utc>) -> Option<Duration> {
    let header = header.trim();
    if !header.is_empty() && header.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(Duration::from_secs(header.parse().unwrap_or(u64::MAX)));
    }
    let date = DateTime::parse_from_rfc2822(header).ok()?;
    Some(date.signed_duration_since(now).to_std().unwrap_or_default())
}

fn context_overflow(code: u16, body: &str) -> bool {
    if !matches!(code, 400 | 413 | 422) {
        return false;
    }
    let parsed = serde_json::from_str::<Value>(body).ok();
    let error = parsed.as_ref().map(|value| value.get("error").unwrap_or(value));
    let error_code = error.and_then(|error| error.get("code")).and_then(Value::as_str);
    if matches!(error_code, Some("context_length_exceeded" | "context_window_exceeded" | "input_too_long")) {
        return true;
    }
    let message = error.and_then(|error| error.get("message")).and_then(Value::as_str)
        .unwrap_or(body).to_ascii_lowercase();
    message.contains("maximum context length")
        || message.contains("context window exceeded")
        || message.contains("prompt is too long")
        || message.contains("exceeds the input token limit")
        || (message.contains("input token count") && message.contains("exceeds the maximum"))
}

fn status_error(code: u16, text: &str, delay: Option<Duration>) -> LlmError {
    let snippet: String = text.chars().take(400).collect();
    if let Some(delay) = delay {
        return LlmError::rate_limited(delay, &snippet);
    }
    let message = format!("HTTP {code}: {snippet}");
    if context_overflow(code, text) {
        LlmError::context_overflow(message)
    } else if code == 429 || code >= 500 {
        LlmError::transient(message)
    } else {
        LlmError::permanent(message)
    }
}

fn agent_for(url: &str, timeout: Option<Duration>) -> Result<ureq::Agent, LlmError> {
    // Streams can legitimately run long: bound connect and idle reads
    // instead of one overall timeout. Agents are cached per
    // (proxy, timeout shape) so the connection pool survives across
    // requests — see `net::cached_agent`.
    let timeout = match timeout {
        Some(t) => super::net::AgentTimeout::Overall(t),
        None => super::net::AgentTimeout::Stream,
    };
    super::net::cached_agent(url, timeout, None).map_err(LlmError::permanent)
}

fn send(
    url: &str,
    headers: &[(&str, &str)],
    body: &Value,
    timeout: Option<Duration>,
    accept: &str,
) -> Result<ureq::Response, (u16, LlmError)> {
    let agent = agent_for(url, timeout).map_err(|e| (0, e))?;
    let mut req = agent.post(url).set("Content-Type", "application/json").set("Accept", accept);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    match req.send_json(body.clone()) {
        Ok(resp) => Ok(resp),
        Err(ureq::Error::Status(code, resp)) => {
            let delay = if code == 429 {
                resp.header("Retry-After").and_then(|header| retry_after(header, Utc::now()))
            } else {
                None
            };
            let text = resp.into_string().unwrap_or_default();
            Err((code, status_error(code, &text, delay)))
        }
        Err(e) => Err((0, LlmError::transient(format!("transport: {e}")))),
    }
}

pub(crate) fn post_json(
    url: &str,
    headers: &[(&str, &str)],
    body: &Value,
    timeout: Duration,
) -> Result<Value, LlmError> {
    let resp = send(url, headers, body, Some(timeout), "application/json").map_err(|(_, e)| e)?;
    // Read and parse separately. A body that cannot be read to the end
    // (connection dropped mid-response, truncated chunked framing) is a
    // network failure, so it is transient and the router retries it; a
    // body that arrives whole but is not JSON will not parse on a retry.
    let text = resp
        .into_string()
        .map_err(|e| LlmError::transient(format!("read: {e}")))?;
    serde_json::from_str(&text)
        .map_err(|e| LlmError::permanent(format!("response is not JSON: {e}")))
}

/// Status codes that mean "this endpoint/parameter combination does not do
/// streaming" rather than "the request is wrong": worth one buffered retry.
fn stream_rejected(code: u16) -> bool {
    matches!(code, 400 | 404 | 405 | 406 | 415 | 422 | 501)
}

/// POST and consume a Server-Sent Events response, calling `on_event` for
/// each event until it returns `Ok(false)` or the stream ends.
pub(crate) fn post_sse(
    url: &str,
    headers: &[(&str, &str)],
    body: &Value,
    on_event: &mut dyn FnMut(SseEvent) -> Result<bool, LlmError>,
) -> Result<(), LlmError> {
    let resp = match send(url, headers, body, None, "text/event-stream") {
        Ok(r) => r,
        Err((code, error)) if stream_rejected(code) && !error.is_context_overflow() => {
            return Err(LlmError::stream_rejected(error.message));
        }
        Err((_, error)) => return Err(error),
    };
    let ctype = resp.content_type().to_string();
    if ctype.contains("application/json") {
        // Some gateways ignore `stream` and answer with a normal JSON body.
        let text = resp.into_string().map_err(|e| LlmError::transient(format!("read: {e}")))?;
        return on_event(SseEvent { event: Some("__json__".into()), data: text }).map(|_| ());
    }
    let mut reader = resp.into_reader();
    let mut parser = SseParser::new();
    let mut buf = [0u8; 8192];
    loop {
        if crate::cancel::aborted() {
            return Err(LlmError::cancelled("stream abandoned by the caller"));
        }
        let n = reader.read(&mut buf).map_err(|e| LlmError::transient(format!("stream read: {e}")))?;
        if n == 0 {
            break;
        }
        for ev in parser.push(&buf[..n]) {
            if !on_event(ev)? {
                return Ok(());
            }
        }
    }
    if let Some(ev) = parser.finish() {
        on_event(ev)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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
}
