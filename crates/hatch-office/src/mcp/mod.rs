//! A small MCP server over newline-delimited JSON-RPC, and the mail and
//! calendar services it serves.
//!
//! The server decides nothing: whether a call may run is settled by the MCP
//! client before the call arrives here. What this side adds is an honest
//! account of what happened. A refusal, a failure and an outcome nobody knows
//! are three different replies, the last one marked with
//! `structuredContent.outcome = "unknown"`.

mod attempts;
pub mod calendar;
pub mod mail;

pub use attempts::{Attempts, SEND_AGAIN_ARG};

use hatch_core::{Error, Result};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;

const PROTOCOL_VERSION: &str = "2024-11-05";

/// One tool as `tools/list` shows it.
pub struct ToolDef {
    pub name: &'static str,
    pub description: String,
    pub input_schema: Value,
}

/// What a server offers.
pub trait Service {
    fn name(&self) -> &'static str;
    /// The tools as this server was started: one that was not switched on is
    /// neither listed nor callable.
    fn tools(&self) -> Vec<ToolDef>;
    /// Run one of the listed tools.
    fn call(&self, tool: &str, args: &Value) -> Result<String>;
}

/// Answer requests from `input` until it ends. `output` carries the protocol
/// and nothing else.
pub fn serve(service: &dyn Service, input: impl BufRead, mut output: impl Write) -> Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = handle(service, &line) {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn handle(service: &dyn Service, line: &str) -> Option<Value> {
    let Ok(request) = serde_json::from_str::<Value>(line) else {
        return Some(failure(&Value::Null, -32700, "Parse error"));
    };
    // A message without an id is a notification: it gets no reply.
    let id = request.get("id")?;
    let params = request.get("params").unwrap_or(&Value::Null);
    let result = match request.get("method").and_then(Value::as_str).unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": service.name(), "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => {
            let tools: Vec<Value> = service
                .tools()
                .into_iter()
                .map(|t| json!({"name": t.name, "description": t.description, "inputSchema": t.input_schema}))
                .collect();
            json!({ "tools": tools })
        }
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
            if !service.tools().iter().any(|t| t.name == name) {
                return Some(failure(id, -32602, &format!("unknown tool `{name}`")));
            }
            let args = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(a) if a.is_object() => a.clone(),
                Some(_) => return Some(failure(id, -32602, "arguments must be an object")),
            };
            outcome(service.call(name, &args))
        }
        other => return Some(failure(id, -32601, &format!("method not found: {other}"))),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn failure(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn outcome(result: Result<String>) -> Value {
    let text = |t: String| json!([{"type": "text", "text": t}]);
    match result {
        Ok(t) => json!({"content": text(t), "isError": false}),
        Err(e @ (Error::UnknownOutcome(_) | Error::PartiallyApplied(_))) => json!({
            "content": text(e.to_string()),
            "isError": true,
            "structuredContent": {"outcome": "unknown"},
        }),
        Err(e) => json!({"content": text(e.to_string()), "isError": true}),
    }
}

/// A bare address: no display name, no second address and nothing that could
/// end the header or the SMTP command it is put in.
fn plain_address(a: &str) -> bool {
    let whole = !a.chars().any(|c| c.is_whitespace() || c.is_control() || "<>,;:\"()[]\\".contains(c));
    whole && a.split_once('@').is_some_and(|(name, host)| !name.is_empty() && !host.is_empty() && !host.contains('@'))
}

/// `$HATCH_HOME`, or `~/.hatch`.
pub fn hatch_home() -> PathBuf {
    match std::env::var_os("HATCH_HOME").filter(|h| !h.is_empty()) {
        Some(home) => PathBuf::from(home),
        None => PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into())).join(".hatch"),
    }
}
