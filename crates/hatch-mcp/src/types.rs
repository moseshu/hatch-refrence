//! MCP server configuration and the tool/resource/prompt descriptors
//! returned by [`Client::list_tools`], [`Client::list_resources`] and
//! [`Client::list_prompts`].
//!
//! `env` and `token_ref` hold **names only** — never secret values. The caller
//! resolves the names to values and passes the resolved map into
//! [`Client::connect`](crate::Client::connect).

use serde::{Deserialize, Serialize};

/// How to reach one MCP server: `stdio` (spawn a child process) or `http`
/// (POST JSON-RPC 2.0 to `url`, accepting a plain JSON reply or an SSE
/// stream). `env` and `token_ref` hold **names only** — never secret values.
/// The caller resolves the names to values and passes the resolved maps
/// into [`Client::connect`](crate::Client::connect) /
/// [`HttpClient::connect`](crate::HttpClient::connect).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    /// Logical name used in tool names (`mcp_<name>_<tool>`) and lookups.
    pub name: String,
    /// `stdio` (default) or `http`.
    pub transport: String,
    /// Command to spawn (stdio only; resolved by the caller; no shell).
    pub command: String,
    pub args: Vec<String>,
    /// Names of environment variables the server needs. Stdio: passed to
    /// the child process. Http: sent as extra request headers under these
    /// names (the caller resolves names to values).
    pub env: Vec<String>,
    /// HTTP endpoint (http transport only), e.g. `http://127.0.0.1:8080/mcp`.
    pub url: String,
    /// Names of environment variables sent as extra HTTP headers (http
    /// transport only). `Authorization` is set from `token_ref` when
    /// present and must not be listed here.
    pub headers: Vec<String>,
    /// Name of a token in the vault (`hatch-vault`) used as this server's
    /// auth token, if any. Stdio: passed to the child as `MCP_TOKEN`.
    /// Http: sent as `Authorization: Bearer <token>`. The caller resolves
    /// it from the vault; the token value is never stored here.
    pub token_ref: Option<String>,
    /// OAuth login for a remote HTTP server (PKCE + static client id;
    /// DCR is a later step). When set, the client logs in via
    /// `hatch mcp login <name>` and refreshes tokens automatically;
    /// `token_ref` is ignored for this server.
    pub oauth: Option<crate::oauth::OAuthClientConfig>,
    /// Per-read timeout in seconds for JSON-RPC replies.
    pub timeout_secs: u64,
    pub enabled: bool,
    /// Offer tools this server lists for the first time without asking.
    /// Off by default: a newly added server's tools stay withheld until the
    /// user confirms them (`hatch mcp review` / `hatch mcp trust`). Writing
    /// `true` here is that confirmation, given ahead of time, for tools
    /// never seen before only: a changed, re-added or re-homed tool is
    /// always held for review.
    pub trust_new_tools: bool,
    /// Tools of this server that only read, by the user's own word. Asking
    /// one again reads again instead of being held as a repeat of the
    /// earlier call. It still needs approval or a grant like any other
    /// tool. What a server claims about its own tools never counts.
    /// It is part of each tool's version ([`crate::trust::tool_digest`]):
    /// adding or removing a tool here puts that tool, and no other, back
    /// to review.
    pub read_only_tools: Vec<String>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        McpServerConfig {
            name: String::new(),
            transport: "stdio".into(),
            command: String::new(),
            args: Vec::new(),
            env: Vec::new(),
            url: String::new(),
            headers: Vec::new(),
            token_ref: None,
            oauth: None,
            timeout_secs: 30,
            enabled: false,
            trust_new_tools: false,
            read_only_tools: Vec::new(),
        }
    }
}

impl McpServerConfig {
    /// Digest of what makes this server *this* server: how it is reached
    /// and launched (transport, command and arguments, URL), and which
    /// credentials and environment it is given (names only). The logical
    /// name, timeout and on/off switches are not part of it, and neither is
    /// `read_only_tools`, which speaks for single tools. A different
    /// identity under the same name is a different server, so its tools
    /// need review again.
    pub fn identity(&self) -> String {
        hatch_core::digest::version_digest("mcp.server", &server_part(&self.identity_value()))
    }

    /// What this configuration says that tool versions depend on: the fields
    /// [`McpServerConfig::identity`] covers ([`server_part`]) and the tools
    /// declared to only read, if any ([`declares_read_only`]). Holds names
    /// and addresses only, never secret values.
    pub fn identity_value(&self) -> serde_json::Value {
        let mut value = serde_json::json!({
            "transport": self.transport,
            "command": self.command,
            "args": self.args,
            "url": self.url,
            "env": self.env,
            "headers": self.headers,
            "token_ref": self.token_ref,
            "oauth": self.oauth,
        });
        let read_only: std::collections::BTreeSet<&String> = self.read_only_tools.iter().collect();
        if !read_only.is_empty() {
            value[READ_ONLY_TOOLS] = serde_json::json!(read_only);
        }
        value
    }
}

const READ_ONLY_TOOLS: &str = "read_only_tools";

/// The part of a [`McpServerConfig::identity_value`] that says which server
/// this is. It is what a connection is made under, and what a change of
/// holds back all of the server's tools.
pub fn server_part(identity: &serde_json::Value) -> serde_json::Value {
    let mut server = identity.clone();
    if let Some(fields) = server.as_object_mut() {
        fields.remove(READ_ONLY_TOOLS);
    }
    server
}

/// Whether a [`McpServerConfig::identity_value`] declares that `tool` only
/// reads.
pub fn declares_read_only(identity: &serde_json::Value, tool: &str) -> bool {
    identity[READ_ONLY_TOOLS].as_array().is_some_and(|tools| tools.iter().any(|t| t == tool))
}

/// One tool offered by an MCP server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    /// The tool's JSON input schema (an object schema; `{}` when absent).
    pub input_schema: serde_json::Value,
    /// The complete definition exactly as the server sent it (annotations,
    /// output schema and any other field included). Versions are computed
    /// from this, never from the model-facing rendering.
    #[serde(default)]
    pub raw: serde_json::Value,
}

/// Parse a `tools/list` result strictly. A list that is missing, not an
/// array, or holds an entry without a usable name, with a non-string
/// description or a non-object input schema, or a repeated name, is an
/// error: an unreadable listing must never pass for "no tools".
/// An MCP tool name: 1–128 characters of `A-Z a-z 0-9 _ - .`, the MCP
/// specification's naming rule. Anything else — spaces, slashes, control
/// or look-alike characters — is refused at discovery: such a name could
/// look the same as another tool's to the user and the model while being a
/// different tool, and `/` would blur the `mcp:<server>/<tool>` identity.
pub fn valid_tool_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// A configured MCP server name: 1–64 characters of `A-Z a-z 0-9 _ -`.
/// The name is half of every tool's identity (`mcp:<server>/<tool>`), so
/// it may not contain the separator or anything that hides it.
pub fn valid_server_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn parse_tool_list(result: &serde_json::Value) -> hatch_core::Result<Vec<ToolInfo>> {
    use hatch_core::Error;
    use serde_json::Value;
    let bad = |why: String| Error::Invalid(format!("unparsable MCP tools/list: {why}"));
    let entries = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("`tools` is missing or not an array".into()))?;
    let mut out: Vec<ToolInfo> = Vec::with_capacity(entries.len());
    for (i, t) in entries.iter().enumerate() {
        let obj = t.as_object().ok_or_else(|| bad(format!("entry {i} is not an object")))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| bad(format!("entry {i} has no name")))?;
        if !valid_tool_name(name) {
            return Err(bad(format!(
                "tool name {name:?} is not a valid MCP tool name (1–128 of A-Z a-z 0-9 _ - .)"
            )));
        }
        let description = match obj.get("description") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(d)) => d.clone(),
            Some(_) => return Err(bad(format!("tool {name}: description is not a string"))),
        };
        let input_schema = match obj.get("inputSchema") {
            None | Some(Value::Null) => serde_json::json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => return Err(bad(format!("tool {name}: inputSchema is not an object"))),
        };
        if out.iter().any(|seen| seen.name == name) {
            return Err(bad(format!("tool {name} is listed twice")));
        }
        out.push(ToolInfo {
            name: name.to_string(),
            description,
            input_schema,
            raw: t.clone(),
        });
    }
    Ok(out)
}

/// Most `tools/list` pages read before the listing is treated as broken.
pub const MAX_TOOL_LIST_PAGES: usize = 100;

/// Read a complete paginated `tools/list`. `fetch(cursor)` returns one
/// page's result (`None` for the first page). Pages are parsed strictly
/// ([`parse_tool_list`]); `nextCursor` absent or null ends the listing, a
/// cursor that is not a string, repeats, or runs past
/// [`MAX_TOOL_LIST_PAGES`] is an error, and a tool listed on two pages is
/// an error. A listing that is not complete is never returned as if it
/// were.
pub fn list_all_tools(
    mut fetch: impl FnMut(Option<&str>) -> hatch_core::Result<serde_json::Value>,
) -> hatch_core::Result<Vec<ToolInfo>> {
    use hatch_core::Error;
    use serde_json::Value;
    let bad = |why: String| Error::Invalid(format!("unparsable MCP tools/list: {why}"));
    let mut out: Vec<ToolInfo> = Vec::new();
    let mut seen_cursors: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_TOOL_LIST_PAGES {
        let page = fetch(cursor.as_deref())?;
        for info in parse_tool_list(&page)? {
            if out.iter().any(|seen| seen.name == info.name) {
                return Err(bad(format!("tool {} is listed on two pages", info.name)));
            }
            out.push(info);
        }
        cursor = match page.get("nextCursor") {
            None | Some(Value::Null) => return Ok(out),
            Some(Value::String(c)) => {
                if seen_cursors.iter().any(|s| s == c) {
                    return Err(bad(format!("nextCursor {c:?} repeats")));
                }
                seen_cursors.push(c.clone());
                Some(c.clone())
            }
            Some(_) => return Err(bad("nextCursor is not a string".into())),
        };
    }
    Err(bad(format!("more than {MAX_TOOL_LIST_PAGES} pages")))
}

#[cfg(test)]
#[path = "../tests/unit/types.rs"]
mod tests;

/// One resource offered by an MCP server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResourceInfo {
    pub uri: String,
    pub name: String,
    pub description: String,
    pub mime_type: Option<String>,
}

/// One prompt template offered by an MCP server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PromptInfo {
    pub name: String,
    pub description: String,
}
