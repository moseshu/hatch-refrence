use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// A mock token endpoint that answers `body` to every POST and
/// counts the calls. Runs on a detached thread until the test
/// process exits.
fn mock_token_server(body: &str) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits2 = Arc::clone(&hits);
    let body = body.to_string();
    std::thread::spawn(move || loop {
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(_) => return,
        };
        hits2.fetch_add(1, Ordering::SeqCst);
        let mut reader = BufReader::new(stream.try_clone().unwrap());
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
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.flush();
    });
    (format!("http://127.0.0.1:{port}/token"), hits)
}

fn session_with_tokens(home: &Path, tokens: OAuthTokens, token_url: &str) -> OAuthSession {
    let store = OAuthStore::new(home, "srv").unwrap();
    store
        .save_config(&OAuthConfig {
            server_url: "http://127.0.0.1:9/mcp".into(),
            client_id: "hatch".into(),
            scopes: vec![],
            authorization_endpoint: "http://127.0.0.1:9/authorize".into(),
            token_endpoint: token_url.into(),
        })
        .unwrap();
    store.save_tokens(&tokens).unwrap();
    OAuthSession::open(
        home,
        "srv",
        &OAuthClientConfig { client_id: "hatch".into(), scopes: vec![] },
        "http://127.0.0.1:9/mcp",
    )
    .unwrap()
}

#[test]
fn concurrent_refresh_posts_exactly_once() {
    let home = tempfile::tempdir().unwrap();
    let (url, hits) = mock_token_server(
        r#"{"access_token":"at-new","refresh_token":"rt-new","expires_in":3600}"#,
    );
    let expired = OAuthTokens {
        access_token: "at-old".into(),
        refresh_token: Some("rt-1".into()),
        expires_at: Some(now_unix() - 10),
    };
    let session = Arc::new(session_with_tokens(home.path(), expired, &url));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let s = Arc::clone(&session);
        handles.push(std::thread::spawn(move || s.access_token().unwrap()));
    }
    let mut got = Vec::new();
    for h in handles {
        got.push(h.join().unwrap());
    }
    assert!(got.iter().all(|t| t == "at-new"));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "8 concurrent callers must cause exactly one refresh POST"
    );
    // The new tokens were persisted.
    let stored = OAuthStore::new(home.path(), "srv").unwrap().load_tokens().unwrap().unwrap();
    assert_eq!(stored.access_token, "at-new");
    assert_eq!(stored.refresh_token.as_deref(), Some("rt-new"));
}

#[test]
fn fresh_token_needs_no_network() {
    let home = tempfile::tempdir().unwrap();
    let (url, hits) =
        mock_token_server(r#"{"access_token":"at-new","expires_in":3600}"#);
    let fresh = OAuthTokens {
        access_token: "at-fresh".into(),
        refresh_token: Some("rt-1".into()),
        expires_at: Some(now_unix() + 3600),
    };
    let session = session_with_tokens(home.path(), fresh, &url);
    assert_eq!(session.access_token().unwrap(), "at-fresh");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[test]
fn no_tokens_is_a_login_error_not_a_silent_empty_token() {
    let home = tempfile::tempdir().unwrap();
    let (url, _) = mock_token_server(r#"{"access_token":"x"}"#);
    let session = session_with_tokens(home.path(), OAuthTokens::default(), &url);
    let err = session.access_token().unwrap_err();
    assert!(err.to_string().contains("hatch mcp login srv"), "must point at login: {err}");
}

#[test]
fn failed_refresh_is_an_error_and_keeps_nothing_new() {
    let home = tempfile::tempdir().unwrap();
    // The mock answers 200 with no access_token: parse fails.
    let (url, _) = mock_token_server(r#"{"error":"invalid_grant"}"#);
    let expired = OAuthTokens {
        access_token: "at-old".into(),
        refresh_token: Some("rt-dead".into()),
        expires_at: Some(now_unix() - 10),
    };
    let session = session_with_tokens(home.path(), expired, &url);
    let err = session.access_token().unwrap_err();
    assert!(err.to_string().contains("refresh failed"), "must say refresh failed: {err}");
    let stored = OAuthStore::new(home.path(), "srv").unwrap().load_tokens().unwrap().unwrap();
    assert_eq!(stored.access_token, "at-old", "failed refresh must not overwrite stored tokens");
}
