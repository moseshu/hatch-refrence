use super::*;
use crate::helper::Helper;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

/// Tiny mock token server: POST /token rotates, POST /revoke records.
/// A refresh token the server has already rotated is rejected, the
/// way a real provider rejects a replayed refresh token.
struct MockServer {
    base: String,
    rotations: Arc<AtomicUsize>,
    rejected: Arc<AtomicUsize>,
    revoked_calls: Arc<AtomicUsize>,
}

impl MockServer {
    fn start(returned_scope: Option<String>) -> (MockServer, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let valid_refresh = Arc::new(Mutex::new("refresh-0".to_string()));
        let rotations = Arc::new(AtomicUsize::new(0));
        let rejected = Arc::new(AtomicUsize::new(0));
        let revoked_calls = Arc::new(AtomicUsize::new(0));
        let srv = MockServer {
            base: format!("http://127.0.0.1:{port}"),
            rotations: rotations.clone(),
            rejected: rejected.clone(),
            revoked_calls: revoked_calls.clone(),
        };
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming().take(64) {
                let Ok(mut s) = stream else { continue };
                // Read until the headers end and the Content-Length
                // body is complete: ureq may split them across
                // segments, and a single read can stop mid-request.
                let mut raw = Vec::new();
                let mut buf = [0u8; 1024];
                let mut content_len = 0usize;
                let mut header_end = None;
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]).into_owned();
                            for line in head.lines().skip(1) {
                                if let Some(v) = line
                                    .strip_prefix("Content-Length:")
                                    .or_else(|| line.strip_prefix("content-length:"))
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            break;
                        }
                    }
                    if raw.len() > 65536 {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                let path = text
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                let body = match header_end {
                    Some(end) => text[end..].to_string(),
                    None => String::new(),
                };
                let mut reply = |status: &str, json: &str| {
                    let _ = write!(
                        s,
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    );
                    let _ = s.flush();
                };
                if path == "/revoke" {
                    revoked_calls.fetch_add(1, Ordering::SeqCst);
                    reply("200 OK", "{}");
                    continue;
                }
                if path != "/token" {
                    reply("404 Not Found", "{}");
                    continue;
                }
                let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let presented = v
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let mut valid = valid_refresh.lock().unwrap();
                if *valid != presented {
                    rejected.fetch_add(1, Ordering::SeqCst);
                    drop(valid);
                    reply("400 Bad Request", "{\"error\":\"invalid_grant\"}");
                    continue;
                }
                let n = rotations.fetch_add(1, Ordering::SeqCst) + 1;
                let next = format!("refresh-{n}");
                *valid = next.clone();
                drop(valid);
                let scope = match &returned_scope {
                    Some(s) => format!(",\"scope\":\"{s}\""),
                    None => String::new(),
                };
                reply(
                    "200 OK",
                    &format!(
                        "{{\"access_token\":\"access-{n}\",\"refresh_token\":\"{next}\",\"expires_in\":3600{scope}}}"
                    ),
                );
            }
        });
        (srv, handle)
    }
}

fn helper_on(home: &Path) -> Helper {
    // `open` creates the vault dir (0700); the file lock lives in it.
    let _ = crate::open(home);
    Helper::load(home, 300, None)
}

fn seed(helper: &Helper, server: &MockServer, scope: &str) {
    let mut rec = TokenRecord::new("access-0");
    rec.connector = Some("mock-mail".into());
    rec.account = Some("alice@example.test".into());
    rec.scope = Some(scope.into());
    rec.provider_url = Some(format!("{}/token", server.base));
    rec.revoke_url = Some(format!("{}/revoke", server.base));
    rec.refresh_token = Some("refresh-0".into());
    rec.refresh_supported = true;
    rec.refresh_url = Some(format!("{}/token", server.base));
    store_locked(helper, "mock", rec).unwrap();
}

#[test]
fn refresh_rotates_and_bumps_generation() {
    let home = tempfile::tempdir().unwrap();
    let (server, _h) = MockServer::start(None);
    let helper = helper_on(home.path());
    seed(&helper, &server, "mail.read mail.send");
    let out = refresh(&helper, &json!({ "name": "mock" })).unwrap();
    assert_eq!(out["refreshed"], "mock");
    assert_eq!(out["generation"], 1);
    let map = helper.tokens().lock().unwrap();
    let rec = map.get("mock").unwrap();
    assert_eq!(rec.value, "access-1");
    assert_eq!(rec.refresh_token.as_deref(), Some("refresh-1"));
    assert_eq!(rec.generation, 1);
    assert_eq!(server.rotations.load(Ordering::SeqCst), 1);
}

#[test]
fn refresh_rejects_tampered_provider_host() {
    let home = tempfile::tempdir().unwrap();
    let (server, _h) = MockServer::start(None);
    let helper = helper_on(home.path());
    seed(&helper, &server, "mail.read");
    // Tamper with the stored refresh URL: point it at another host.
    {
        let mut map = helper.tokens().lock().unwrap();
        let rec = map.get_mut("mock").unwrap();
        rec.refresh_url = Some("http://192.0.2.99/token".into());
    }
    helper.save().unwrap();
    let err = refresh(&helper, &json!({ "name": "mock" })).unwrap_err();
    assert_eq!(err.0, "refresh_provider_mismatch");
    // The token is untouched.
    let map = helper.tokens().lock().unwrap();
    assert_eq!(map.get("mock").unwrap().value, "access-0");
    assert_eq!(server.rotations.load(Ordering::SeqCst), 0);
}

#[test]
fn refresh_rejects_account_and_scope_mismatch() {
    let home = tempfile::tempdir().unwrap();
    let (server, _h) = MockServer::start(None);
    let helper = helper_on(home.path());
    seed(&helper, &server, "mail.read");
    let err = refresh(
        &helper,
        &json!({ "name": "mock", "account": "bob@example.test" }),
    )
    .unwrap_err();
    assert_eq!(err.0, "refresh_account_mismatch");
    let err = refresh(&helper, &json!({ "name": "mock", "scope": "mail.send" })).unwrap_err();
    assert_eq!(err.0, "refresh_scope_mismatch");
    assert_eq!(server.rotations.load(Ordering::SeqCst), 0);
}

#[test]
fn refresh_rejects_widened_scope_from_provider() {
    let home = tempfile::tempdir().unwrap();
    let (server, _h) = MockServer::start(Some("mail.read mail.send mail.admin".into()));
    let helper = helper_on(home.path());
    seed(&helper, &server, "mail.read mail.send");
    let err = refresh(&helper, &json!({ "name": "mock" })).unwrap_err();
    assert_eq!(err.0, "refresh_scope_mismatch");
    let map = helper.tokens().lock().unwrap();
    assert_eq!(map.get("mock").unwrap().value, "access-0");
}

#[test]
fn concurrent_refresh_rotates_without_replay() {
    let home = tempfile::tempdir().unwrap();
    let (server, _h) = MockServer::start(None);
    let helper_a = helper_on(home.path());
    seed(&helper_a, &server, "mail.read");
    let helper_b = helper_on(home.path());
    let a = Arc::new(helper_a);
    let b = Arc::new(helper_b);
    let mut threads = Vec::new();
    for i in 0..4 {
        let h = if i % 2 == 0 { a.clone() } else { b.clone() };
        threads.push(std::thread::spawn(move || {
            refresh(&h, &json!({ "name": "mock" })).unwrap()
        }));
    }
    let mut gens: Vec<u64> = threads
        .into_iter()
        .map(|t| t.join().unwrap()["generation"].as_u64().unwrap())
        .collect();
    gens.sort_unstable();
    assert_eq!(gens, vec![1, 2, 3, 4], "each rotation wins once, in order");
    // No thread ever presented a stale refresh token.
    assert_eq!(server.rejected.load(Ordering::SeqCst), 0);
    assert_eq!(server.rotations.load(Ordering::SeqCst), 4);
}

#[test]
fn revoke_blocks_every_use_and_clears_secrets() {
    let home = tempfile::tempdir().unwrap();
    let (server, _h) = MockServer::start(None);
    let helper = helper_on(home.path());
    seed(&helper, &server, "mail.read");
    let out = revoke(&helper, &json!({ "name": "mock" })).unwrap();
    assert_eq!(out["revoked"], "mock");
    assert_eq!(out["provider_revoked"], true);
    assert_eq!(server.revoked_calls.load(Ordering::SeqCst), 1);
    // Every use is refused.
    let map = helper.tokens().lock().unwrap();
    assert!(usable_value(&map, "mock").is_err());
    let err = usable_value(&map, "mock").unwrap_err();
    assert_eq!(err.0, "revoked");
    drop(map);
    // The file no longer holds the secret material.
    let text = std::fs::read_to_string(crate::vault_path(home.path())).unwrap();
    assert!(!text.contains("access-0"), "access token must be gone from the file");
    assert!(!text.contains("refresh-0"), "refresh token must be gone from the file");
    assert!(text.contains("\"revoked\":true"), "revocation is persisted");
    // A second revoke is a no-op success.
    let again = revoke(&helper, &json!({ "name": "mock" })).unwrap();
    assert_eq!(again["already"], true);
    // Refresh after revoke is refused without touching the provider.
    let err = refresh(&helper, &json!({ "name": "mock" })).unwrap_err();
    assert_eq!(err.0, "revoked");
    assert_eq!(server.rotations.load(Ordering::SeqCst), 0);
}

#[test]
fn revoke_without_endpoint_still_blocks_locally() {
    let home = tempfile::tempdir().unwrap();
    let (server, _h) = MockServer::start(None);
    let helper = helper_on(home.path());
    seed(&helper, &server, "mail.read");
    {
        let mut map = helper.tokens().lock().unwrap();
        map.get_mut("mock").unwrap().revoke_url = None;
    }
    helper.save().unwrap();
    let out = revoke(&helper, &json!({ "name": "mock" })).unwrap();
    assert_eq!(out["provider_revoked"], false);
    assert_eq!(server.revoked_calls.load(Ordering::SeqCst), 0);
    let map = helper.tokens().lock().unwrap();
    assert!(map.get("mock").unwrap().revoked);
}

#[test]
fn url_host_and_scope_subset() {
    assert_eq!(url_host("http://127.0.0.1:8080/token").as_deref(), Some("127.0.0.1"));
    assert_eq!(url_host("https://Example.TEST/x").as_deref(), Some("example.test"));
    assert_eq!(url_host("not-a-url"), None);
    assert!(scope_subset(Some("a b"), Some("a")));
    assert!(!scope_subset(Some("a"), Some("a b")));
    assert!(scope_subset(None, Some("a b")));
    assert!(scope_subset(Some("a"), None));
}
