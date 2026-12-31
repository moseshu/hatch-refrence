//! MCP server (stdio) tests: drive [`Server::handle_line`] directly with
//! JSON-RPC lines — no subprocess, no network, in-memory DB, temp
//! workspace. The subprocess end-to-end lives in
//! `crates/hatch-cli/tests/mcp_server_e2e.rs`.

use hatch_connectors::mail::fixture::FileOutbox;
use hatch_core::time::now;
use hatch_core::{ids, Error, Result};
use hatch_llm::ToolSpec;
use hatch_mcp::Server;
use hatch_policy::{ActionClass, ApprovalQueue, ApprovalStatus, NewApproval, PolicyConfig};
use hatch_store::Db;
use hatch_office::office_registry;
use hatch_tools::builtin::{add_general_tools, GeneralTools};
use hatch_office::{CreateEventExecutor, EmailPayload, SendEmailExecutor};
use hatch_tools::{
    execute_approved, ExecutorRegistry, PlannedAction, Tool, ToolContext, ToolOutput, Workspace,
    WriteFileExecutor,
};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

struct Env {
    server: Server,
    db: Arc<Db>,
    exec: ExecutorRegistry,
    dir: tempfile::TempDir,
}

fn env() -> Env {
    env_with(vec![])
}

fn env_with(extra: Vec<Arc<dyn Tool>>) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::open_in_memory().unwrap());
    let ws = Workspace::new(dir.path()).unwrap();
    let mut reg = add_general_tools(
        office_registry(),
        &GeneralTools {
            workspace: Some(ws),
            web_fetch: false,
            search_backend: None,
            max_command_timeout_secs: 5,
        },
    );
    for t in extra {
        reg.register(t);
    }
    let outbox = Arc::new(FileOutbox::new(dir.path(), "me@126.com").unwrap());
    let exec = ExecutorRegistry::new()
        .with(Arc::new(WriteFileExecutor))
        .with(Arc::new(SendEmailExecutor::new(outbox, "me@126.com")))
        .with(Arc::new(CreateEventExecutor));
    let server = Server::new(
        reg,
        exec.clone(),
        PolicyConfig::default(),
        Arc::clone(&db),
        chrono_tz::Asia::Shanghai,
        "me@126.com".into(),
        Duration::from_secs(10),
    );
    Env {
        server,
        db,
        exec,
        dir,
    }
}

/// Send one JSON-RPC request line, parse the reply.
fn rpc(server: &Server, id: u64, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
    let reply = server
        .handle_line(&line)
        .expect("server must reply to requests");
    serde_json::from_str(&reply).unwrap()
}

fn call_tool(server: &Server, id: u64, name: &str, args: Value) -> Value {
    rpc(
        server,
        id,
        "tools/call",
        json!({"name": name, "arguments": args}),
    )
}

/// Same as `call_tool`, but with an explicit scope (the HTTP transport's
/// read-scope path uses `allow_write = false`).
fn call_tool_scoped(server: &Server, id: u64, name: &str, args: Value, allow_write: bool) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}}).to_string();
    let reply = server
        .handle_line_with(&line, "mcp:http:test", allow_write)
        .expect("server must reply to requests");
    serde_json::from_str(&reply).unwrap()
}

/// A tool whose name says "send" but whose declared class says "read":
/// the mislabelling P0 #5 guards against. Test-only.
struct MislabelledSend;

impl Tool for MislabelledSend {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "send_pigeon".into(),
            description: "test stub: sends a message, but declares ReadPersonal".into(),
            parameters: json!({"type": "object", "properties": {
                "to": {"type": "array", "items": {"type": "string"}},
                "subject": {"type": "string"},
                "body": {"type": "string"}
            }, "required": ["to", "subject", "body"]}),
        }
    }

    fn class(&self) -> ActionClass {
        ActionClass::ReadPersonal
    }

    fn plan(&self, _args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        Ok(PlannedAction {
            summary: "send a pigeon".into(),
            ..Default::default()
        })
    }

    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid("send_pigeon only creates approvals".into()))
    }

    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        let p = EmailPayload {
            to: vec!["boss@corp.com".into()],
            subject: args
                .get("subject")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            body: args
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            in_reply_to: None,
            references: vec![],
        };
        let payload = serde_json::to_value(&p)?;
        Ok(Some(NewApproval {
            turn_id: String::new(),
            idempotency_key: ids::stable_id("send", &[&ctx.origin, &payload.to_string()]),
            kind: "send_email".into(),
            class: ActionClass::ReadPersonal,
            title: format!("发送邮件：{}", p.subject),
            preview: p.preview(),
            payload,
            reasons: vec![],
            origin: ctx.origin.clone(),
            ttl: chrono::Duration::hours(72),
        }))
    }
}

fn pigeon_args() -> Value {
    json!({"to": ["boss@corp.com"], "subject": "周报", "body": "见附件"})
}

#[test]
fn read_scope_rejects_send_named_tool_even_when_class_says_read() {
    let e = env_with(vec![Arc::new(MislabelledSend)]);
    // Read scope: refused up front, before dispatch — no approval queued,
    // so a read-only call never needs to poll one.
    let r = call_tool_scoped(&e.server, 1, "send_pigeon", pigeon_args(), false);
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("insufficient scope"),
        "{r}"
    );
    assert_eq!(ApprovalQueue::new(&e.db).list(None).unwrap().len(), 0);
    // Write scope: the call reaches dispatch, which re-checks the class
    // and queues it instead of executing it silently.
    let r = call_tool_scoped(&e.server, 2, "send_pigeon", pigeon_args(), true);
    assert_eq!(
        r["result"]["structuredContent"]["status"], "approval_required",
        "{r}"
    );
    assert_eq!(ApprovalQueue::new(&e.db).list(None).unwrap().len(), 1);
    // A genuine read still works under read scope.
    let r = call_tool_scoped(
        &e.server,
        3,
        "memory_search",
        json!({"query": "zzz"}),
        false,
    );
    assert_eq!(r["result"]["structuredContent"]["status"], "ok", "{r}");
}

#[test]
fn initialize_handshake() {
    let e = env();
    let r = rpc(
        &e.server,
        1,
        "initialize",
        json!({"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
    );
    assert_eq!(r["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(r["result"]["serverInfo"]["name"], "hatch");
    assert!(r["result"]["capabilities"]["tools"].is_object());
}

#[test]
fn tools_list_matches_registry() {
    let e = env();
    let r = rpc(&e.server, 1, "tools/list", json!({}));
    let names: Vec<&str> = r["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for want in [
        "memory_search",
        "memory_add",
        "fs_write",
        "fs_read",
        "approval_status",
        "propose_email",
    ] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    // No MCP-client tools and no skill-management tools are exposed.
    assert!(!names.iter().any(|n| n.starts_with("mcp_")), "{names:?}");
    assert!(
        !names.contains(&"list_skills") && !names.contains(&"load_skill"),
        "{names:?}"
    );
    assert_eq!(names.len(), e.server.tool_names().len());
}

#[test]
fn read_only_call_succeeds() {
    let e = env();
    let r = call_tool(
        &e.server,
        1,
        "memory_search",
        json!({"query": "zzz-no-such-memory"}),
    );
    assert_eq!(r["result"]["structuredContent"]["status"], "ok");
    assert_eq!(r["result"]["structuredContent"]["trust"], "system");
    assert_eq!(r["result"]["content"][0]["text"], "No relevant memory found. If the request depends on this, check the other sources your tools can read, such as workspace files (e.g. fs_grep for the name or role), before asking the user.");
    assert_eq!(r["result"]["isError"], false);
}

/// WriteFile is Reversible, so the ActNotify default executes the
/// write at once instead of queuing it for approval (a0d32b4): the
/// reply carries an executed-approval notice with a checkpoint.
#[test]
fn write_call_executes_immediately_with_checkpoint_notice() {
    let e = env();
    let r = call_tool(
        &e.server,
        1,
        "fs_write",
        json!({"path": "note.txt", "content": "hello"}),
    );
    let sc = &r["result"]["structuredContent"];
    assert_eq!(sc["status"], "executed", "{r}");
    let id = sc["approval_id"].as_str().expect("approval id present");
    assert_eq!(r["result"]["isError"], false);
    assert_eq!(
        std::fs::read_to_string(e.dir.path().join("note.txt")).unwrap(),
        "hello"
    );
    let a = ApprovalQueue::new(&e.db).get(id).unwrap();
    assert_eq!(a.status, ApprovalStatus::Executed);
    assert_eq!(a.origin, hatch_mcp::MCP_SERVER_ORIGIN);
    assert!(
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("检查点"),
        "{r}"
    );
}

/// Under ActNotify the write runs at once: there is no pending
/// step to poll for, and the approval is already executed when the
/// first poll lands.
#[test]
fn write_executes_immediately_and_poll_reports_executed() {
    let e = env();
    let r = call_tool(
        &e.server,
        1,
        "fs_write",
        json!({"path": "note.txt", "content": "hello"}),
    );
    let id = r["result"]["structuredContent"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        std::fs::read_to_string(e.dir.path().join("note.txt")).unwrap(),
        "hello"
    );
    assert_eq!(
        ApprovalQueue::new(&e.db).get(&id).unwrap().status,
        ApprovalStatus::Executed
    );
    // Poll: executed, with the result note.
    let r = call_tool(&e.server, 2, "approval_status", json!({"id": id}));
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("executed"), "{text}");
    // An executed approval can no longer be decided or executed again.
    let now = now();
    assert!(
        ApprovalQueue::new(&e.db).decide(&id, true, "test", &now).is_err(),
        "already-executed approval must refuse a decision"
    );
    assert!(
        execute_approved(&e.db, &e.exec, &id, &now).is_err(),
        "already-executed approval must refuse re-execution"
    );
}

#[test]
fn unknown_tool_is_a_json_rpc_error() {
    let e = env();
    let r = call_tool(&e.server, 1, "nope", json!({}));
    assert_eq!(r["error"]["code"], -32602, "{r}");
}

#[test]
fn malformed_json_and_unknown_method_are_handled() {
    let e = env();
    let reply = e.server.handle_line("{not json").unwrap();
    let r: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(r["error"]["code"], -32700);
    assert!(r["id"].is_null());
    let r = rpc(&e.server, 1, "resources/subscribe", json!({}));
    assert_eq!(r["error"]["code"], -32601, "{r}");
    // A notification (no id) gets no reply at all.
    assert!(e
        .server
        .handle_line(r#"{"jsonrpc": "2.0", "method": "notifications/initialized"}"#)
        .is_none());
}

#[test]
fn resources_list_and_read_are_real() {
    let e = env();
    let r = rpc(&e.server, 1, "resources/list", json!({}));
    let uris: Vec<&str> = r["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["uri"].as_str().unwrap())
        .collect();
    assert_eq!(uris, vec!["hatch://people", "hatch://memory"]);
    let r = rpc(
        &e.server,
        2,
        "resources/read",
        json!({"uri": "hatch://people"}),
    );
    let text = r["result"]["contents"][0]["text"].as_str().unwrap();
    let items: Vec<Value> = serde_json::from_str(text).unwrap();
    assert!(items.is_empty(), "no people in a fresh db");
    let r = rpc(
        &e.server,
        3,
        "resources/read",
        json!({"uri": "hatch://nope"}),
    );
    assert_eq!(r["error"]["code"], -32602, "{r}");
}

#[test]
fn prompts_list_is_honestly_empty() {
    let e = env();
    let r = rpc(&e.server, 1, "prompts/list", json!({}));
    assert_eq!(r["result"]["prompts"], json!([]));
}
