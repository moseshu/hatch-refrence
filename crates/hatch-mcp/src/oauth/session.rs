//! One logged-in MCP server: the config + tokens on disk, the tokens
//! in memory, and the single place refreshes happen.
//!
//! Refresh deduplication: `access_token()` holds one mutex across the
//! freshness check and any refresh. Concurrent callers serialize on
//! that mutex; a caller that waited re-checks freshness first, so one
//! expired token causes exactly one refresh request no matter how many
//! threads asked at once.
//!
//! A failed refresh is a plain error — the caller must not keep using
//! the old token. When there is no refresh token at all the error says
//! to run the login command.

use super::discovery::discover;
use super::flow::{begin_login, exchange_code, now_unix, refresh};
use super::loopback::PendingLogin;
use super::store::{OAuthClientConfig, OAuthConfig, OAuthStore, OAuthTokens};
use hatch_core::{Error, Result};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

/// How early (seconds) an access token counts as expired.
const REFRESH_MARGIN_SECS: i64 = 60;

/// How long the login command waits for the browser redirect.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(180);

/// A live OAuth session for one MCP server.
pub struct OAuthSession {
    /// Server name (for error messages and the login hint).
    name: String,
    config: OAuthConfig,
    store: OAuthStore,
    /// Tokens in memory, guarded by the same mutex that serializes
    /// refreshes (see the module docs).
    tokens: Mutex<OAuthTokens>,
}

impl OAuthSession {
    /// Open the session for `server`: load the cached config (discovered
    /// endpoints) or discover them from the server URL, then load any
    /// stored tokens. Discovery runs only when no config is cached.
    pub fn open(
        home: &Path,
        server: &str,
        client: &OAuthClientConfig,
        server_url: &str,
    ) -> Result<Self> {
        let store = OAuthStore::new(home, server)?;
        let config = match store.load_config()? {
            Some(c) => c,
            None => {
                let meta = discover(server_url)?;
                let c = OAuthConfig {
                    server_url: server_url.to_string(),
                    client_id: client.client_id.clone(),
                    scopes: client.scopes.clone(),
                    authorization_endpoint: meta.authorization_endpoint,
                    token_endpoint: meta.token_endpoint,
                };
                store.save_config(&c)?;
                c
            }
        };
        let tokens = store.load_tokens()?.unwrap_or_default();
        Ok(OAuthSession { name: server.to_string(), config, store, tokens: Mutex::new(tokens) })
    }

    /// The server name this session is for.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A usable access token: the stored one while fresh, otherwise a
    /// refresh (deduplicated across threads). Errors when there is no
    /// token and no refresh token — the caller must run the login flow.
    pub fn access_token(&self) -> Result<String> {
        let mut guard = self.tokens.lock().map_err(|_| {
            Error::Connector("oauth: token lock poisoned".into())
        })?;
        if guard.is_fresh(now_unix(), REFRESH_MARGIN_SECS) {
            return Ok(guard.access_token.clone());
        }
        let Some(rt) = guard.refresh_token.clone() else {
            return Err(Error::Connector(format!(
                "mcp server {}: no OAuth token — run `hatch mcp login {}` first",
                self.name, self.name
            )));
        };
        let fresh = refresh(&self.config, &rt).map_err(|e| {
            Error::Connector(format!(
                "mcp server {}: token refresh failed ({e}) — run `hatch mcp login {}` to log in again",
                self.name, self.name
            ))
        })?;
        *guard = fresh.clone();
        self.store.save_tokens(&fresh)?;
        Ok(fresh.access_token)
    }

    /// Force a refresh after a 401: the token looked fresh by expiry
    /// but the server rejected it (revoked, or clock skew). `stale` is
    /// the token that got the 401 — when another thread already
    /// refreshed past it, the new token is returned without a second
    /// network call. A failed refresh is an error, never a silent
    /// retry with the dead token.
    pub fn refresh_after_401(&self, stale: &str) -> Result<String> {
        let mut guard = self.tokens.lock().map_err(|_| {
            Error::Connector("oauth: token lock poisoned".into())
        })?;
        if guard.access_token != stale && guard.is_fresh(now_unix(), REFRESH_MARGIN_SECS) {
            return Ok(guard.access_token.clone());
        }
        let Some(rt) = guard.refresh_token.clone() else {
            return Err(Error::Connector(format!(
                "mcp server {}: token rejected and no refresh token — run `hatch mcp login {}` to log in again",
                self.name, self.name
            )));
        };
        let fresh = refresh(&self.config, &rt).map_err(|e| {
            Error::Connector(format!(
                "mcp server {}: token refresh failed ({e}) — run `hatch mcp login {}` to log in again",
                self.name, self.name
            ))
        })?;
        *guard = fresh.clone();
        self.store.save_tokens(&fresh)?;
        Ok(fresh.access_token)
    }

    /// Start the interactive login: returns the authorization URL to
    /// open in a browser and the pending login. The URL is printed by
    /// the caller — never logged with any token in it (it carries only
    /// the challenge and state, which are single-use).
    pub fn begin_login(&self) -> Result<(String, PendingLogin)> {
        begin_login(&self.config)
    }

    /// Finish a login: wait for the redirect code, exchange it, and
    /// store the tokens.
    pub fn finish_login(&self, pending: PendingLogin) -> Result<()> {
        let redirect_uri = pending.redirect_uri().to_string();
        let verifier = pending.verifier().to_string();
        let config = pending.config().clone();
        let code = pending.wait_for_code(LOGIN_TIMEOUT)?;
        let tokens = exchange_code(&config, &redirect_uri, &code, &verifier)?;
        *self.tokens.lock().map_err(|_| {
            Error::Connector("oauth: token lock poisoned".into())
        })? = tokens.clone();
        self.store.save_tokens(&tokens)?;
        Ok(())
    }

    /// Forget the stored tokens (logout). The config stays.
    pub fn logout(&self) -> Result<()> {
        *self.tokens.lock().map_err(|_| {
            Error::Connector("oauth: token lock poisoned".into())
        })? = OAuthTokens::default();
        self.store.clear_tokens()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/oauth/session.rs"]
mod tests;
