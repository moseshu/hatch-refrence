//! Per-server OAuth storage: token and config in **separate files**,
//! each mode `0600`, under `<home>/mcp-oauth/<server>/` (dir `0700`).
//!
//! * `config.json` — no secrets: server URL, client id, scopes, and the
//!   discovered authorization + token endpoints.
//! * `tokens.json` — secrets only: access token, refresh token (when the
//!   server issued one), expiry. No config mixed in.
//!
//! Writes are atomic (temp file in the same directory, then rename) and
//! the mode is tightened after every write; a missing file reads as
//! "nothing stored yet", a corrupt file is an error (never silently
//! wiped). Server names are validated like vault token names
//! (`[A-Za-z0-9_-]`, 1–64 chars) so the directory name cannot escape.

use hatch_core::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// The static client registration for one MCP server (from
/// `[[mcp_servers]]` config; DCR is a later step, so the client id is
/// configured, not registered at runtime).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OAuthClientConfig {
    /// Client id shown to the authorization server.
    pub client_id: String,
    /// Scopes to request, e.g. `["mcp:tools"]`.
    pub scopes: Vec<String>,
}

/// What `config.json` holds: the server identity plus the endpoints
/// discovery found. No secret material.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthConfig {
    /// The MCP server URL (the resource).
    pub server_url: String,
    /// Static client id.
    pub client_id: String,
    /// Requested scopes.
    pub scopes: Vec<String>,
    /// Authorization endpoint (discovered).
    pub authorization_endpoint: String,
    /// Token endpoint (discovered).
    pub token_endpoint: String,
}

/// What `tokens.json` holds: secrets only.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthTokens {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix seconds when the access token expires, if the server said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

impl OAuthTokens {
    /// Fresh when there is a token and (when an expiry is known) it is
    /// more than `margin_secs` in the future. A token with no known
    /// expiry is treated as fresh — the server will 401 if it is dead,
    /// and the client's 401 path refreshes then.
    pub fn is_fresh(&self, now_unix: i64, margin_secs: i64) -> bool {
        if self.access_token.is_empty() {
            return false;
        }
        match self.expires_at {
            Some(exp) => exp > now_unix + margin_secs,
            None => true,
        }
    }
}

/// The storage directory for one server: `<home>/mcp-oauth/<server>/`.
pub fn oauth_dir(home: &Path, server: &str) -> Result<PathBuf> {
    validate_server_name(server)?;
    Ok(home.join("mcp-oauth").join(server))
}

/// A server name is valid when it is non-empty, at most 64 characters,
/// and contains only ASCII letters, digits, `_`, or `-` (same rule as
/// vault token names).
pub fn validate_server_name(server: &str) -> Result<()> {
    let ok = !server.is_empty()
        && server.chars().count() <= 64
        && server
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "invalid MCP server name for OAuth storage (must be 1-64 chars of [A-Za-z0-9_-]): {server:?}"
        )))
    }
}

/// One server's two files.
pub struct OAuthStore {
    dir: PathBuf,
}

impl OAuthStore {
    pub fn new(home: &Path, server: &str) -> Result<Self> {
        Ok(OAuthStore { dir: oauth_dir(home, server)? })
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.json")
    }

    pub fn tokens_path(&self) -> PathBuf {
        self.dir.join("tokens.json")
    }

    /// Load the config, or `None` when no login has discovered one yet.
    pub fn load_config(&self) -> Result<Option<OAuthConfig>> {
        load_json(&self.config_path())
    }

    /// Load the tokens, or `None` when the server has never been logged
    /// into (or was logged out).
    pub fn load_tokens(&self) -> Result<Option<OAuthTokens>> {
        load_json(&self.tokens_path())
    }

    pub fn save_config(&self, config: &OAuthConfig) -> Result<()> {
        write_json_0600(&self.dir, &self.config_path(), config)
    }

    pub fn save_tokens(&self, tokens: &OAuthTokens) -> Result<()> {
        write_json_0600(&self.dir, &self.tokens_path(), tokens)
    }

    /// Delete the stored tokens (logout). The config stays: discovery
    /// does not need to run again.
    pub fn clear_tokens(&self) -> Result<()> {
        match fs::remove_file(self.tokens_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::Io(e)),
        }
    }
}

fn load_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| Error::Invalid(format!("cannot parse {}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Io(e)),
    }
}

/// Write JSON atomically (temp file + rename) with mode `0600`, creating
/// the directory (`0700`) when needed.
fn write_json_0600<T: Serialize>(dir: &Path, path: &Path, value: &T) -> Result<()> {
    create_dir_0700(dir)?;
    let text = serde_json::to_string_pretty(value)?;
    let tmp = dir.join(format!(".{}.tmp.{}", path.file_name().unwrap().to_string_lossy(), std::process::id()));
    {
        let mut file = create_file_0600(&tmp)?;
        use std::io::Write;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    tighten_file(path);
    Ok(())
}

#[cfg(unix)]
fn create_dir_0700(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(Error::Io)
}

#[cfg(not(unix))]
fn create_dir_0700(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).map_err(Error::Io)
}

#[cfg(unix)]
fn create_file_0600(path: &Path) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(Error::Io)
}

#[cfg(not(unix))]
fn create_file_0600(path: &Path) -> Result<fs::File> {
    fs::File::create(path).map_err(Error::Io)
}

#[cfg(unix)]
fn tighten_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn tighten_file(_path: &Path) {}

#[cfg(test)]
#[path = "../../tests/unit/oauth/store.rs"]
mod tests;
