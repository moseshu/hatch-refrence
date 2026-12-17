use super::super::flow::begin_login;
use super::super::store::OAuthConfig;
use std::time::Duration;

fn test_config() -> OAuthConfig {
    OAuthConfig {
        server_url: "http://127.0.0.1:9/mcp".into(),
        client_id: "hatch".into(),
        scopes: vec!["mcp:tools".into()],
        authorization_endpoint: "http://127.0.0.1:9/authorize".into(),
        token_endpoint: "http://127.0.0.1:9/token".into(),
    }
}

fn state_of(url: &str) -> String {
    url.split("state=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap()
        .to_string()
}

#[test]
fn wait_for_code_accepts_matching_state_and_rejects_mismatch() {
    let (url, pending) = begin_login(&test_config()).unwrap();
    let redirect = pending.redirect_uri().to_string();
    let state = state_of(&url);
    let good = std::thread::spawn(move || {
        pending.wait_for_code(Duration::from_secs(10)).unwrap()
    });
    // Simulate the authorization server redirecting the browser.
    let target = format!("{redirect}?code=auth-code-1&state={state}");
    let resp = ureq::get(&target).call();
    assert!(resp.is_ok(), "redirect page should answer 200: {resp:?}");
    assert_eq!(good.join().unwrap(), "auth-code-1");

    // Wrong state: the login refuses the code.
    let (_, pending2) = begin_login(&test_config()).unwrap();
    let redirect2 = pending2.redirect_uri().to_string();
    let bad = std::thread::spawn(move || pending2.wait_for_code(Duration::from_secs(10)));
    let target2 = format!("{redirect2}?code=auth-code-2&state=wrong-state");
    let _ = ureq::get(&target2).call();
    assert!(
        bad.join().unwrap().is_err(),
        "a redirect with the wrong state must be rejected"
    );
}

#[test]
fn wait_for_code_times_out_and_closes() {
    let (_, pending) = begin_login(&test_config()).unwrap();
    let start = std::time::Instant::now();
    let err = pending.wait_for_code(Duration::from_millis(200)).unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(5), "timeout must not hang");
    assert!(err.to_string().contains("timed out"), "error must say timed out: {err}");
}
