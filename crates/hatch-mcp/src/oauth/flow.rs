//! The authorization-code flow with PKCE S256 over a loopback redirect.
//!
//! The caller drives the three steps so the CLI can print the URL, wait
//! for the browser redirect, and exchange the code separately:
//!
//! 1. [`begin_login`] — bind the loopback listener, build the auth URL
//!    (with `code_challenge` + `state`).
//! 2. [`PendingLogin::wait_for_code`](super::loopback::PendingLogin) —
//!    accept one redirect, verify the state, return the code.
//! 3. [`exchange_code`] — POST the code (+ `code_verifier`) to the token
//!    endpoint.
//!
//! Token-endpoint calls are `application/x-www-form-urlencoded` (RFC
//! 6749).

use super::loopback::PendingLogin;
use super::pkce::{challenge_s256, new_state, new_verifier};
use super::store::{OAuthConfig, OAuthTokens};
use hatch_core::{Error, Result};
use serde_json::Value;
use std::net::TcpListener;
use std::time::Duration;

/// Unix seconds now.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Percent-encode a form value (RFC 3986 unreserved set passes through).
fn encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Bind 127.0.0.1 on an ephemeral port and build the authorization URL
/// (PKCE S256 + state). Returns the URL (print it / open it) and the
/// pending login.
pub fn begin_login(config: &OAuthConfig) -> Result<(String, PendingLogin)> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| {
        Error::Connector(format!("oauth: cannot bind loopback listener: {e}"))
    })?;
    let port = listener.local_addr().map_err(Error::from)?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let state = new_state();
    let verifier = new_verifier();
    let challenge = challenge_s256(&verifier);
    let scope = config.scopes.join(" ");
    let url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
        config.authorization_endpoint,
        encode(&config.client_id),
        encode(&redirect_uri),
        encode(&scope),
        encode(&state),
        encode(&challenge),
    );
    Ok((
        url,
        PendingLogin::new(listener, redirect_uri, state, verifier, config.clone()),
    ))
}

/// POST form fields to a token endpoint and parse the token response.
/// `grant_type` + fields are the body; the response must carry an
/// `access_token`. A missing new refresh token keeps `keep_refresh`.
fn post_token(
    token_url: &str,
    fields: &[(&str, &str)],
    keep_refresh: Option<String>,
) -> Result<OAuthTokens> {
    let body = fields
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .build();
    let resp = agent
        .post(token_url)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string(&body)
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => {
                Error::Connector(format!("oauth: token endpoint returned HTTP {code}"))
            }
            ureq::Error::Transport(_) => {
                Error::Connector("oauth: could not reach the token endpoint".into())
            }
        })?;
    let json: Value = resp.into_json().map_err(|_| {
        Error::Connector("oauth: token endpoint returned non-JSON".into())
    })?;
    parse_token_response(&json, keep_refresh)
}

/// Read a token-endpoint JSON body into [`OAuthTokens`].
fn parse_token_response(json: &Value, keep_refresh: Option<String>) -> Result<OAuthTokens> {
    let access_token = json
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Connector("oauth: token response has no access_token".into()))?
        .to_string();
    // A refresh response may omit a new refresh token: the old one
    // stays valid (RFC 6749 §6).
    let refresh_token = json
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(keep_refresh);
    let expires_at = json
        .get("expires_in")
        .and_then(Value::as_i64)
        .map(|secs| now_unix() + secs);
    Ok(OAuthTokens { access_token, refresh_token, expires_at })
}

/// Exchange `code` at the token endpoint (with the PKCE verifier) and
/// return the tokens. The redirect URI must match the one the login
/// started with.
pub fn exchange_code(
    config: &OAuthConfig,
    redirect_uri: &str,
    code: &str,
    verifier: &str,
) -> Result<OAuthTokens> {
    post_token(
        &config.token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", &config.client_id),
            ("code_verifier", verifier),
        ],
        None,
    )
}

/// Refresh the access token with a refresh token. Returns the new
/// tokens (old refresh token kept when the server issues no new one).
pub fn refresh(config: &OAuthConfig, refresh_token: &str) -> Result<OAuthTokens> {
    post_token(
        &config.token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", &config.client_id),
        ],
        Some(refresh_token.to_string()),
    )
}

#[cfg(test)]
#[path = "../../tests/unit/oauth/flow.rs"]
mod tests;
