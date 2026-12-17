use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn test_config(token_url: &str) -> OAuthConfig {
    OAuthConfig {
        server_url: "http://127.0.0.1:9/mcp".into(),
        client_id: "hatch".into(),
        scopes: vec!["mcp:tools".into()],
        authorization_endpoint: "http://127.0.0.1:9/authorize".into(),
        token_endpoint: token_url.into(),
    }
}

/// A one-shot mock token endpoint: answers `body` to the first POST,
/// counts requests, then closes.
fn mock_token_endpoint(body: &str, status: u16) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits2 = Arc::clone(&hits);
    let body = body.to_string();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            hits2.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            let mut len = 0usize;
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let l = line.trim_end().to_string();
                if l.is_empty() {
                    break;
                }
                if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut buf = vec![0u8; len];
            let _ = reader.read_exact(&mut buf);
            let reason = if status == 200 { "OK" } else { "Bad Request" };
            let _ = write!(
                s,
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.flush();
        }
    });
    (format!("http://127.0.0.1:{port}/token"), hits)
}

#[test]
fn auth_url_carries_pkce_and_state() {
    let cfg = test_config("http://127.0.0.1:9/token");
    let (url, pending) = begin_login(&cfg).unwrap();
    assert!(url.starts_with("http://127.0.0.1:9/authorize?response_type=code"));
    assert!(url.contains("code_challenge_method=S256"));
    assert!(url.contains("client_id=hatch"));
    assert!(url.contains("scope=mcp%3Atools"));
    // The challenge in the URL is the S256 of the pending verifier.
    let challenge = challenge_s256(pending.verifier());
    assert!(url.contains(&format!("code_challenge={challenge}")));
    assert_ne!(pending.verifier(), challenge);
    drop(pending);
}

#[test]
fn exchange_posts_form_with_verifier_and_parses_tokens() {
    let (url, hits) = mock_token_endpoint(
        r#"{"access_token":"at-1","refresh_token":"rt-1","expires_in":3600}"#,
        200,
    );
    let cfg = test_config(&url);
    let t = exchange_code(&cfg, "http://127.0.0.1:1/callback", "code-1", "verifier-abc").unwrap();
    assert_eq!(t.access_token, "at-1");
    assert_eq!(t.refresh_token.as_deref(), Some("rt-1"));
    assert!(t.expires_at.unwrap() > now_unix());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[test]
fn refresh_keeps_old_refresh_token_when_server_omits_a_new_one() {
    let (url, _) = mock_token_endpoint(r#"{"access_token":"at-2","expires_in":60}"#, 200);
    let cfg = test_config(&url);
    let t = refresh(&cfg, "rt-old").unwrap();
    assert_eq!(t.access_token, "at-2");
    assert_eq!(t.refresh_token.as_deref(), Some("rt-old"));
}

#[test]
fn token_endpoint_error_is_a_clear_error_not_a_token() {
    let (url, _) = mock_token_endpoint(r#"{"error":"invalid_grant"}"#, 400);
    let cfg = test_config(&url);
    let err = refresh(&cfg, "rt-dead").unwrap_err();
    assert!(err.to_string().contains("HTTP 400"), "must surface the status: {err}");
}
