//! Stdio JSON-RPC 2.0 client for one MCP server.
//!
//! The server is spawned as a child process with piped stdin/stdout/stderr
//! and spoken to with newline-delimited JSON. Reads run on a background
//! thread and are collected with a timeout, so a hung server fails instead
//! of blocking the agent forever. A token (when the caller supplies one) is
//! passed to the child only as the `MCP_TOKEN` env var: never logged, never
//! stored in [`McpServerConfig`](crate::McpServerConfig) — the config holds
//! the token's *name* (`token_ref`) only.

use crate::types::{McpServerConfig, PromptInfo, ResourceInfo, ToolInfo};
use hatch_core::{Error, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Protocol version this client negotiates.
pub const PROTOCOL_VERSION: &str = "2024-11-05";

const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// A connected MCP server process.
pub struct Client {
    name: String,
    child: Child,
    stdin: ChildStdin,
    /// Lines read from the server's stdout by the reader thread.
    rx: mpsc::Receiver<String>,
    next_id: u64,
    timeout: Duration,
}

/// How far a request got before it failed. For a tool call that is the
/// difference between "did not run", "failed" and "nobody knows".
#[derive(Debug)]
pub(crate) enum RequestError {
    /// It never reached the server.
    NotSent(Error),
    /// The server answered that it refused or failed.
    Refused(Error),
    /// It may have reached the server, and there is no usable answer.
    NoReply(Error),
}

pub(crate) type Exchange<T> = std::result::Result<T, RequestError>;

impl RequestError {
    /// For a request that changes nothing: only the message matters.
    pub(crate) fn into_error(self) -> Error {
        match self {
            RequestError::NotSent(e) | RequestError::Refused(e) | RequestError::NoReply(e) => e,
        }
    }

    /// For a tool call, which may change something.
    fn into_call_error(self) -> Error {
        match self {
            RequestError::NotSent(e) => Error::not_attempted(e.to_string()),
            RequestError::Refused(e) => e,
            RequestError::NoReply(e) => {
                Error::UnknownOutcome(format!("the call was sent, but no reliable reply came back: {e}"))
            }
        }
    }
}

/// What a `tools/call` request came to. A reply whose result is not a tool
/// result says nothing about the call.
pub(crate) fn call_result(reply: Exchange<Value>, name: &str) -> Result<Value> {
    let result = reply.map_err(RequestError::into_call_error)?;
    match tool_result_defect(&result) {
        None => Ok(result),
        Some(defect) => Err(Error::UnknownOutcome(format!(
            "mcp server {name}: the call was sent, but its result is damaged: {defect}"
        ))),
    }
}

/// What is wrong with `result` as a tool result. The protocol requires
/// `content`, a list of typed blocks. The other fields may be left out, but
/// not be `null`: a flag that says neither yes nor no cannot be relied on.
fn tool_result_defect(result: &Value) -> Option<&'static str> {
    if !result.is_object() {
        return Some("it is not an object");
    }
    let Some(content) = result["content"].as_array() else {
        return Some("`content` is missing or not a list");
    };
    if !content.iter().all(whole_block) {
        return Some("a `content` block is incomplete or of an unknown type");
    }
    if result.get("isError").is_some_and(|v| !v.is_boolean()) {
        return Some("`isError` is not a boolean");
    }
    if result.get("structuredContent").is_some_and(|v| !v.is_object()) {
        return Some("`structuredContent` is not an object");
    }
    None
}

/// Whether a content block has the fields its type requires. A type the
/// protocol does not have cannot be read, so it is not whole either.
fn whole_block(block: &Value) -> bool {
    let texts = |of: &Value, keys: &[&str]| keys.iter().all(|k| of[*k].is_string());
    match block["type"].as_str() {
        Some("text") => texts(block, &["text"]),
        Some("image" | "audio") => texts(block, &["data", "mimeType"]),
        Some("resource_link") => texts(block, &["uri", "name"]),
        Some("resource") => {
            let resource = &block["resource"];
            texts(resource, &["uri"]) && (texts(resource, &["text"]) || texts(resource, &["blob"]))
        }
        _ => false,
    }
}

/// Validate one JSON-RPC 2.0 response object: it must carry the request
/// `id`, must not carry an `error`, and its `result` is returned. An error
/// without an id is no answer to this request in particular: it may be a late
/// one to an earlier request. Only a whole error object is a refusal; a
/// damaged one, `null` included, or one next to a result, is no usable
/// answer.
/// Shared by the stdio and HTTP clients.
pub(crate) fn check_rpc_response(resp: &Value, id: u64, method: &str, name: &str) -> Exchange<Value> {
    let theirs = resp.get("id").unwrap_or(&Value::Null);
    let ours = theirs.as_u64() == Some(id);
    if let Some(err) = resp.get("error").filter(|_| ours || theirs.is_null()) {
        let (code, msg) = (err["code"].as_i64(), err["message"].as_str());
        return Err(match (code, msg, resp.get("result")) {
            (Some(code), Some(msg), None) => {
                let error = Error::Connector(format!("mcp server {name}: `{method}` failed ({code}): {msg}"));
                if ours { RequestError::Refused(error) } else { RequestError::NoReply(error) }
            }
            _ => RequestError::NoReply(Error::Invalid(format!(
                "mcp server {name}: the error reply to `{method}` is damaged"
            ))),
        });
    }
    if !ours {
        return Err(RequestError::NoReply(Error::Invalid(format!(
            "mcp server {name}: reply id mismatch for `{method}`"
        ))));
    }
    Ok(resp.get("result").cloned().unwrap_or(Value::Null))
}

/// A string field of a JSON object, `""` when absent.
pub(crate) fn field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// An array field of a JSON object, empty when absent.
pub(crate) fn items(v: &Value, key: &str) -> Vec<Value> {
    v.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

impl Client {
    /// Spawn the server, run `initialize`, then send
    /// `notifications/initialized`. `resolved_env` maps the env-var *names*
    /// in `cfg.env` to their values (resolved by the caller). When `token`
    /// is `Some`, it is set as the child's `MCP_TOKEN` env var and never
    /// logged. One reconnect attempt is made (re-spawn + re-initialize
    /// once) on spawn/IO failure or initialize failure.
    pub fn connect(
        cfg: &McpServerConfig,
        resolved_env: &HashMap<String, String>,
        token: Option<&str>,
    ) -> Result<Self> {
        match Self::try_connect(cfg, resolved_env, token) {
            Ok(c) => Ok(c),
            Err(first) => Self::try_connect(cfg, resolved_env, token).map_err(|second| {
                Error::Connector(format!(
                    "mcp server {}: connect failed after one retry (first: {first}; retry: {second})",
                    cfg.name
                ))
            }),
        }
    }

    fn try_connect(
        cfg: &McpServerConfig,
        resolved_env: &HashMap<String, String>,
        token: Option<&str>,
    ) -> Result<Self> {
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .envs(resolved_env.iter())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(t) = token {
            cmd.env("MCP_TOKEN", t);
        }
        let mut child = cmd.spawn().map_err(|e| {
            Error::Connector(format!(
                "mcp server {}: failed to spawn `{}`: {e}",
                cfg.name, cfg.command
            ))
        })?;
        let no = |what: &str| Error::Connector(format!("mcp server {}: no {what}", cfg.name));
        let stdin = child.stdin.take().ok_or_else(|| no("stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| no("stdout"))?;
        // Drain stderr so a chatty server can never block on a full pipe.
        if let Some(err) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut r = BufReader::new(err);
                let mut buf = String::new();
                while r.read_line(&mut buf).map(|n| n > 0).unwrap_or(false) {
                    buf.clear();
                }
            });
        }
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            let mut line = String::new();
            while r.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
                if tx.send(line.trim_end().to_string()).is_err() {
                    break;
                }
                line.clear();
            }
        });
        let secs = if cfg.timeout_secs == 0 {
            DEFAULT_TIMEOUT_SECS
        } else {
            cfg.timeout_secs
        };
        let timeout = Duration::from_secs(secs);
        let mut client = Client {
            name: cfg.name.clone(),
            child,
            stdin,
            rx,
            next_id: 1,
            timeout,
        };
        let init = client.request(
            "initialize",
            Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "hatch", "version": "0.1.0"},
            })),
        )?;
        if init
            .get("protocolVersion")
            .and_then(Value::as_str)
            .is_none()
        {
            return Err(Error::Invalid(format!(
                "mcp server {}: initialize reply has no protocolVersion",
                client.name
            )));
        }
        client.notify("notifications/initialized", None)?;
        Ok(client)
    }

    pub fn ping(&mut self) -> Result<()> {
        self.request("ping", None)?;
        Ok(())
    }

    /// List tools, parsing strictly ([`crate::types::parse_tool_list`]).
    pub fn list_tools(&mut self) -> Result<Vec<ToolInfo>> {
        crate::types::list_all_tools(|cursor| {
            let params = match cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            self.request("tools/list", Some(params))
        })
    }

    /// Call a tool. The error says whether it ran: [`Error::NotAttempted`]
    /// when the call never left, [`Error::UnknownOutcome`] when it may have
    /// run but no reliable reply came back, anything else when the server
    /// answered with an error.
    pub fn call_tool(&mut self, name: &str, args: Value) -> Result<Value> {
        let reply = self.exchange("tools/call", Some(json!({"name": name, "arguments": args})));
        call_result(reply, &self.name)
    }

    pub fn list_resources(&mut self) -> Result<Vec<ResourceInfo>> {
        let r = self.request("resources/list", Some(json!({})))?;
        Ok(items(&r, "resources")
            .iter()
            .map(|t| ResourceInfo {
                uri: field(t, "uri"),
                name: field(t, "name"),
                description: field(t, "description"),
                mime_type: t
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .collect())
    }

    pub fn read_resource(&mut self, uri: &str) -> Result<Value> {
        self.request("resources/read", Some(json!({"uri": uri})))
    }

    pub fn list_prompts(&mut self) -> Result<Vec<PromptInfo>> {
        let r = self.request("prompts/list", Some(json!({})))?;
        Ok(items(&r, "prompts")
            .iter()
            .map(|t| PromptInfo {
                name: field(t, "name"),
                description: field(t, "description"),
            })
            .collect())
    }

    fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        self.exchange(method, params).map_err(RequestError::into_error)
    }

    /// Send one request and wait for its reply (up to `timeout`). Messages
    /// that are not a reply, and replies to earlier requests that came too
    /// late, are skipped.
    fn exchange(&mut self, method: &str, params: Option<Value>) -> Exchange<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut req = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(p) = params {
            req["params"] = p;
        }
        if let Ok(Some(status)) = self.child.try_wait() {
            return Err(RequestError::NotSent(Error::Connector(format!(
                "mcp server {}: the process has exited ({status}); `{method}` was not sent",
                self.name
            ))));
        }
        self.write_line(&req.to_string()).map_err(RequestError::NoReply)?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let line = self.recv_line(method, deadline).map_err(RequestError::NoReply)?;
            if line.is_empty() {
                continue;
            }
            let resp: Value = serde_json::from_str(&line).map_err(|e| {
                RequestError::NoReply(Error::Invalid(format!(
                    "mcp server {}: malformed JSON-RPC reply to `{method}`: {e}",
                    self.name
                )))
            })?;
            let late = resp.get("id").and_then(Value::as_u64).is_some_and(|theirs| theirs < id);
            if late || resp.get("method").is_some() {
                continue;
            }
            return check_rpc_response(&resp, id, method, &self.name);
        }
    }

    /// Read one line, waiting until `deadline` at most.
    fn recv_line(&self, method: &str, deadline: Instant) -> Result<String> {
        match self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(l) => Ok(l),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(Error::Connector(format!(
                "mcp server {}: timed out after {}s waiting for `{method}` reply",
                self.name,
                self.timeout.as_secs()
            ))),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Error::Connector(format!(
                "mcp server {}: stdout closed (EOF) while waiting for `{method}`",
                self.name
            ))),
        }
    }

    /// Send a notification (no `id`, no reply expected).
    fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        let mut req = json!({"jsonrpc": "2.0", "method": method});
        if let Some(p) = params {
            req["params"] = p;
        }
        self.write_line(&req.to_string())
    }

    fn write_line(&mut self, line: &str) -> Result<()> {
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Best effort: the child must not outlive the client.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
