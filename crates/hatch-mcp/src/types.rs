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
        }
    }
}

impl McpServerConfig {
    /// Digest of what makes this server *this* server: how it is reached
    /// and launched (transport, command and arguments, URL), and which
    /// credentials and environment it is given (names only). The logical
    /// name, timeout and on/off switches are not part of it. A different
    /// identity under the same name is a different server, so its tools
    /// need review again.
    pub fn identity(&self) -> String {
        hatch_core::digest::version_digest("mcp.server", &self.identity_value())
    }

    /// The fields [`McpServerConfig::identity`] covers, as stored with a
    /// tool's trust record so a reviewer can see what changed. Holds names
    /// and addresses only, never secret values.
    pub fn identity_value(&self) -> serde_json::Value {
        serde_json::json!({
            "transport": self.transport,
            "command": self.command,
            "args": self.args,
            "url": self.url,
            "env": self.env,
            "headers": self.headers,
            "token_ref": self.token_ref,
            "oauth": self.oauth,
        })
    }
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
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn paginated_tool_lists_are_read_completely_or_not_at_all() {
        let pages = |p: Vec<serde_json::Value>| {
            move |cursor: Option<&str>| -> hatch_core::Result<serde_json::Value> {
                let i = cursor.map(|c| c.trim_start_matches('p').parse::<usize>().unwrap()).unwrap_or(0);
                Ok(p[i].clone())
            }
        };
        let all = list_all_tools(pages(vec![
            json!({"tools": [{"name": "a"}], "nextCursor": "p1"}),
            json!({"tools": [{"name": "b"}], "nextCursor": "p2"}),
            json!({"tools": [{"name": "c"}], "nextCursor": null}),
        ]))
        .unwrap();
        let names: Vec<&str> = all.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);

        // A tool on two pages, a looping cursor, or a malformed cursor.
        assert!(list_all_tools(pages(vec![
            json!({"tools": [{"name": "a"}], "nextCursor": "p1"}),
            json!({"tools": [{"name": "a"}]}),
        ]))
        .is_err());
        assert!(list_all_tools(pages(vec![
            json!({"tools": [{"name": "a"}], "nextCursor": "p1"}),
            json!({"tools": [{"name": "b"}], "nextCursor": "p1"}),
        ]))
        .is_err());
        assert!(list_all_tools(pages(vec![json!({"tools": [], "nextCursor": 7})])).is_err());
        // A broken later page fails the whole listing.
        assert!(list_all_tools(pages(vec![
            json!({"tools": [{"name": "a"}], "nextCursor": "p1"}),
            json!({"tools": "nope"}),
        ]))
        .is_err());
        // An endless server is cut off.
        let mut n = 0;
        assert!(list_all_tools(|_| {
            n += 1;
            Ok(json!({"tools": [], "nextCursor": format!("p{n}")}))
        })
        .is_err());
    }

    #[test]
    fn tool_lists_parse_strictly() {
        let tools = parse_tool_list(&json!({"tools": [
            {"name": "a", "description": "x", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}},
            {"name": "b"},
        ]}))
        .unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].raw["annotations"]["readOnlyHint"], json!(true));
        assert_eq!(tools[1].input_schema, json!({}));
        assert!(parse_tool_list(&json!({"tools": []})).unwrap().is_empty());
        assert!(valid_tool_name("get-order.v2_x"));
        assert!(valid_server_name("lab_eu-1"));
        for bad in ["", "lab/eu", "lab:eu", "lab eu"] {
            assert!(!valid_server_name(bad), "{bad:?}");
        }
        for bad in [
            json!({}),
            json!({"tools": "not-a-list"}),
            json!({"tools": [1]}),
            json!({"tools": [{"description": "no name"}]}),
            json!({"tools": [{"name": "a", "description": 3}]}),
            json!({"tools": [{"name": "a", "inputSchema": "x"}]}),
            json!({"tools": [{"name": "a"}, {"name": "a"}]}),
            // Names that could pass for another tool, or blur the identity.
            json!({"tools": [{"name": "lookup"}, {"name": "lookup "}]}),
            json!({"tools": [{"name": " "}]}),
            json!({"tools": [{"name": "a/b"}]}),
            json!({"tools": [{"name": "lооkup"}]}),
            json!({"tools": [{"name": "x".repeat(129)}]}),
        ] {
            assert!(parse_tool_list(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn server_identity_covers_launch_and_credentials_but_not_name_or_timeouts() {
        let base = McpServerConfig {
            name: "lab".into(),
            command: "/usr/bin/env".into(),
            args: vec!["python3".into(), "server.py".into()],
            ..Default::default()
        };
        let id = base.identity();
        let same = McpServerConfig { name: "renamed".into(), timeout_secs: 5, enabled: true, trust_new_tools: true, ..base.clone() };
        assert_eq!(same.identity(), id);
        for changed in [
            McpServerConfig { args: vec!["python3".into(), "server.py".into(), "--profile=x".into()], ..base.clone() },
            McpServerConfig { command: "/usr/local/bin/env".into(), ..base.clone() },
            McpServerConfig { token_ref: Some("other".into()), ..base.clone() },
            McpServerConfig { transport: "http".into(), url: "http://127.0.0.1:1/mcp".into(), ..base.clone() },
        ] {
            assert_ne!(changed.identity(), id);
        }
    }
}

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
