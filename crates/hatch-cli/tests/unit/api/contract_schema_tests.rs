//! What a real daemon answers, held against the published contract
//! (`api/openapi.json`): who may call each endpoint, which statuses and
//! error codes it answers with, and the exact shape of the bodies and
//! stream frames of tasks, chat and approvals. A field that is renamed,
//! retyped, dropped or added without the contract fails here.

use super::client_auth::{registry_path, DaemonRegistry};
use super::contract_spec::Contract;
use super::server_tests::{env, raw, start, start_with_registry, Env};
use super::{ApiCtx, ApiError};
use crate::app::App;
use crate::commands::task_resident::ResidentWorker;
use hatch_agent::SessionStore;
use hatch_core::client_tokens::Scope;
use hatch_core::time::now;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, Router, ToolCall};
use hatch_policy::{ActionClass, ApprovalQueue, NewApproval};
use hatch_workers::RouterFactory;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const TOKEN: &str = "tok-123";

/// A client whose every reply is checked against the contract.
struct Client {
    addr: SocketAddr,
    contract: Contract,
}

impl Client {
    fn call(&self, method: &str, template: &str, id: &str, body: &str) -> (u16, Value) {
        let path = with_id(template, id);
        let auth = format!("Bearer {TOKEN}");
        let (status, headers, text) =
            raw(self.addr, method, &path, &[("Authorization", &auth)], body);
        let body: Value = serde_json::from_str(&text).unwrap();
        self.contract.check_reply(method, template, status, &body);
        let request_id = header(&headers, "x-request-id");
        assert!(request_id.starts_with("req_"), "{method} {path}: {headers:?}");
        // A task has an `error` of its own, which is text.
        if body["error"].is_object() {
            assert_eq!(body["error"]["request_id"], request_id);
        }
        (status, body)
    }

    fn expect(&self, status: u16, method: &str, template: &str, id: &str, body: &str) -> Value {
        let (got, reply) = self.call(method, template, id, body);
        assert_eq!(got, status, "{method} {template}: {reply}");
        reply
    }
}

fn header(headers: &[(String, String)], name: &str) -> String {
    let found = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name));
    found.map(|(_, v)| v.clone()).unwrap_or_default()
}

/// The path of `template` with every parameter set to `id`.
fn with_id(template: &str, id: &str) -> String {
    template
        .split('/')
        .map(|s| if s.starts_with('{') { id } else { s })
        .collect::<Vec<_>>()
        .join("/")
}

/// An environment with a workspace, whose model calls one tool, then answers.
fn with_model(tool: &'static str, arguments: Value) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut app = App::open(Some(dir.path())).unwrap();
    app.config.workspace.root = workspace.to_string_lossy().into_owned();
    let mut ctx = ApiCtx::new(Arc::new(app));
    ctx.router_factory = Arc::new(move || {
        let arguments = arguments.clone();
        let calls = AtomicU64::new(0);
        Ok(Router::single(Arc::new(FnModel::new("stub", move |_| {
            Ok(if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ChatResponse::calls(vec![ToolCall {
                    id: "c-1".into(),
                    name: tool.into(),
                    arguments: arguments.clone(),
                }])
            } else {
                ChatResponse::text("甲方案成本更低。")
            })
        }))))
    });
    Env { _dir: dir, ctx: Arc::new(ctx) }
}

/// Who may call each endpoint, asked over HTTP. What to expect comes from
/// the contract alone, so an exception anywhere in the server shows.
#[test]
fn every_endpoint_asks_for_the_access_the_contract_states() {
    let env = env();
    let registry = registry_path(env._dir.path());
    let token = |name: &str, scopes: Vec<Scope>| {
        let mut clients = DaemonRegistry::load(&registry).unwrap();
        let (_, token) = clients.create(name, scopes).unwrap();
        clients.save(&registry).unwrap();
        format!("Bearer {token}")
    };
    let reader = token("reader", vec![Scope::Read]);
    let writer = token("writer", vec![Scope::Read, Scope::Write]);
    let (addr, shutdown) = start_with_registry(&env, None, Some(registry.clone()), 100_000);
    let contract = Contract::load();
    let operations = contract.operations();
    assert!(!operations.is_empty());
    for (method, template, operation) in &operations {
        let path = with_id(template, "nope");
        let ask = |auth: Option<&str>| {
            let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("Authorization", *a)).collect();
            let body = if method == "GET" { "" } else { "{}" };
            let (status, _, text) = raw(addr, method, &path, &headers, body);
            let body: Value = serde_json::from_str(&text).unwrap();
            contract.check_reply(method, template, status, &body);
            (status, body["error"]["code"].as_str().unwrap_or_default().to_string())
        };
        let needs = operation["x-required-scope"].as_str().unwrap();
        for stranger in [None, Some("Bearer nope")] {
            assert_eq!(ask(stranger).0 == 401, needs != "none", "{method} {template} by a stranger");
        }
        let (status, code) = ask(Some(&reader));
        assert_ne!(status, 401, "{method} {template} by a reader");
        assert_eq!(code == "insufficient_scope", needs == "write", "{method} {template} by a reader");
        let (status, code) = ask(Some(&writer));
        assert_ne!(status, 401, "{method} {template} by a writer");
        assert_ne!(code, "insufficient_scope", "{method} {template} by a writer");
    }
    shutdown.store(true, Ordering::SeqCst);
}

#[test]
fn tasks_answer_as_the_contract_says() {
    let env = env();
    let (addr, shutdown) = start(&env, Some(TOKEN.into()), 1000);
    let client = Client { addr, contract: Contract::load() };
    let goal = r#"{"title": "比较两种方案", "idempotency_key": "k1"}"#;
    let created = client.expect(202, "POST", "/v1/tasks", "", goal);
    let id = created["id"].as_str().unwrap();
    assert_eq!(client.expect(202, "POST", "/v1/tasks", "", goal)["duplicate"], true);
    client.expect(409, "POST", "/v1/tasks", "", r#"{"title": "别的", "idempotency_key": "k1"}"#);
    client.expect(400, "POST", "/v1/tasks", "", r#"{"kind": "nope"}"#);
    client.expect(404, "GET", "/v1/tasks/{id}", "task_nope", "");

    // Run it, so that the detail has steps to show.
    let routers: RouterFactory = Arc::new(|| {
        Ok(Router::single(Arc::new(FnModel::new("stub", |_| {
            Ok(ChatResponse::text("结论：甲方案成本更低。"))
        }))))
    });
    assert!(ResidentWorker::with_routers(&env.ctx.app, Some(routers)).sweep_once());
    let shown = client.expect(200, "GET", "/v1/tasks/{id}", id, "");
    assert_eq!(shown["steps"].as_array().map(|s| s.is_empty()), Some(false), "{shown}");
    let events = client.expect(200, "GET", "/v1/tasks/{id}/events", id, "");
    assert_ne!(events["events"], json!([]));
    let stream = read_events(addr, id);
    let names = client.contract.check_frames("GET", "/v1/tasks/{id}/events", &stream);
    assert!(names.iter().any(|n| n == "task_event"), "{stream}");

    let other = client.expect(202, "POST", "/v1/tasks", "", r#"{"title": "另一件事"}"#);
    let other = other["id"].as_str().unwrap();
    client.expect(200, "POST", "/v1/tasks/{id}/command", other, r#"{"expected_version": 1, "summary": "先看价格"}"#);
    client.expect(409, "POST", "/v1/tasks/{id}/command", other, r#"{"expected_version": 1, "summary": "再看时间"}"#);
    client.expect(200, "POST", "/v1/tasks/{id}/cancel", other, "{}");
    client.expect(409, "POST", "/v1/tasks/{id}/cancel", other, "{}");
    let list = client.expect(200, "GET", "/v1/tasks", "", "");
    assert_eq!(list["tasks"].as_array().map(Vec::len), Some(2));
    shutdown.store(true, Ordering::SeqCst);
}

/// The start of a task's event stream, which never ends on its own, up to
/// its first whole event.
fn read_events(addr: SocketAddr, id: &str) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let request = format!(
        "GET /v1/tasks/{id}/events HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nAccept: text/event-stream\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).unwrap();
    let (mut seen, mut chunk) = (Vec::new(), [0u8; 4096]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let n = stream.read(&mut chunk).unwrap();
        seen.extend_from_slice(&chunk[..n]);
        // Decoded only when whole: a chunk may end inside a character.
        let text = String::from_utf8_lossy(&seen).into_owned();
        let body = text.split_once("\r\n\r\n").map_or("", |(_, body)| body);
        if let Some(event) = body.find("event: ") {
            if let Some(end) = body[event..].find("\n\n") {
                return body[..event + end].to_string();
            }
        }
        assert!(n > 0, "the stream ended early: {text}");
    }
    panic!("no event within the deadline");
}

#[test]
fn chat_answers_as_the_contract_says() {
    let env = with_model("memory_search", json!({"query": "方案"}));
    let session = SessionStore::new(&env.ctx.app.db).create("test", &now()).unwrap();
    let (addr, shutdown) = start(&env, Some(TOKEN.into()), 1000);
    let client = Client { addr, contract: Contract::load() };
    const SEND: &str = "/v1/sessions/{id}/messages";
    let ask = r#"{"text": "哪个方案便宜？"}"#;
    client.expect(200, "POST", SEND, &session, ask);
    client.expect(404, "POST", SEND, "nope", ask);
    let refused = client.expect(400, "POST", SEND, &session, "{}");
    assert_eq!(refused["error"]["fields"][0]["field"], "text");
    assert_eq!(refused["error"]["retryable"], false);
    let image = r#"{"text": "看图", "images": [{"media_type": "image/png"}]}"#;
    let refused = client.expect(400, "POST", SEND, &session, image);
    assert_eq!(refused["error"]["fields"][0]["field"], "images[0].data");
    assert_eq!(client.expect(400, "POST", SEND, &session, "{")["error"]["code"], "invalid_json");

    let auth = format!("Bearer {TOKEN}");
    let headers = [("Authorization", auth.as_str()), ("Accept", "text/event-stream")];
    let path = with_id(SEND, &session);
    let (status, reply, stream) = raw(addr, "POST", &path, &headers, ask);
    assert_eq!(status, 200);
    assert!(header(&reply, "x-request-id").starts_with("req_"));
    let names = client.contract.check_frames("POST", SEND, &stream);
    assert!(names.iter().any(|n| n == "tool_call"), "{stream}");
    assert_eq!(names.last().map(String::as_str), Some("done"), "{stream}");
    // Before a stream starts, a refusal is the ordinary error body.
    let (status, _, text) = raw(addr, "POST", &path, &headers, "{}");
    client.contract.check_reply("POST", SEND, status, &serde_json::from_str(&text).unwrap());
    assert_eq!(status, 400);
    shutdown.store(true, Ordering::SeqCst);

    // The one frame no scripted turn produces.
    let failed = ApiError::new(200, "turn_failed", "模型出错").to_json("req_x");
    client.contract.check_frames("POST", SEND, &format!("event: error\ndata: {failed}\n\n"));
}

/// A command waits for the user, and the stream says so before it ends.
#[test]
fn a_turn_that_proposes_something_names_its_approval() {
    let env = with_model("shell_run", json!({"command": "ls"}));
    let db = &env.ctx.app.db;
    let session = SessionStore::new(db).create("test", &now()).unwrap();
    let (addr, shutdown) = start(&env, Some(TOKEN.into()), 1000);
    const SEND: &str = "/v1/sessions/{id}/messages";
    let auth = format!("Bearer {TOKEN}");
    let headers = [("Authorization", auth.as_str()), ("Accept", "text/event-stream")];
    let (status, _, stream) = raw(addr, "POST", &with_id(SEND, &session), &headers, r#"{"text": "看看有哪些文件"}"#);
    assert_eq!(status, 200);
    let names = Contract::load().check_frames("POST", SEND, &stream);
    assert!(names.ends_with(&["approval_needed".to_string(), "done".to_string()]), "{stream}");
    let client = Client { addr, contract: Contract::load() };
    let open = client.expect(200, "GET", "/v1/approvals", "", "");
    let id = open["approvals"][0]["id"].as_str().unwrap();
    assert!(stream.contains(id), "{stream}");
    shutdown.store(true, Ordering::SeqCst);
}

/// No model and a broken configuration are two different answers.
#[test]
fn chat_says_what_is_wrong_with_the_configuration() {
    let contract = Contract::load();
    const SEND: &str = "/v1/sessions/{id}/messages";
    for broken in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ApiCtx::new(Arc::new(App::open(Some(dir.path())).unwrap()));
        if broken {
            ctx.router_factory = Arc::new(|| Err(ApiError::misconfigured("未知模型 fast")));
        }
        let session = SessionStore::new(&ctx.app.db).create("test", &now()).unwrap();
        let e = super::chat::run_turn_json(&ctx, &session, &json!({"text": "你好"})).unwrap_err();
        assert_eq!(e.code, if broken { "configuration_error" } else { "model_not_configured" });
        contract.check_reply("POST", SEND, e.status, &e.to_json("req_x"));
    }
    // A working model is not enough: the tools of a turn need a workspace
    // that is there and a sandbox that is known.
    for broken in ["workspace", "sandbox"] {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::open(Some(dir.path())).unwrap();
        let missing = dir.path().join("missing").to_string_lossy().into_owned();
        match broken {
            "workspace" => app.config.workspace.root = missing.clone(),
            _ => app.config.sandbox.mode = "nope".into(),
        }
        let mut ctx = ApiCtx::new(Arc::new(app));
        ctx.router_factory = Arc::new(|| {
            Ok(Router::single(Arc::new(FnModel::new("stub", |_| panic!("no turn may begin")))))
        });
        let env = Env { _dir: dir, ctx: Arc::new(ctx) };
        let session = SessionStore::new(&env.ctx.app.db).create("test", &now()).unwrap();
        let (addr, shutdown) = start(&env, Some(TOKEN.into()), 1000);
        let client = Client { addr, contract: Contract::load() };
        let shown = client.expect(200, "GET", "/v1/capabilities", "", "");
        let list = shown["capabilities"].as_array().unwrap();
        let chat = list.iter().find(|c| c["id"] == "chat").unwrap();
        assert_eq!(chat["state"], "unavailable", "{broken}");
        let ask = r#"{"text": "你好"}"#;
        let refused = client.expect(503, "POST", SEND, &session, ask);
        assert_eq!(refused["error"]["code"], "configuration_error", "{broken}");
        assert_eq!(refused["error"]["message"], chat["detail"], "{broken}");
        assert!(!refused.to_string().contains(&missing), "{refused}");
        // Asked for a stream, it is refused before one starts.
        let auth = format!("Bearer {TOKEN}");
        let headers = [("Authorization", auth.as_str()), ("Accept", "text/event-stream")];
        let (status, _, text) = raw(addr, "POST", &with_id(SEND, &session), &headers, ask);
        assert_eq!(status, 503, "{broken}: {text}");
        contract.check_reply("POST", SEND, status, &serde_json::from_str(&text).unwrap());
        assert!(env.ctx.running.lock().unwrap().is_empty(), "{broken}");
        shutdown.store(true, Ordering::SeqCst);
    }
    let e = ApiError::from(hatch_core::Error::Config("执行器配置失败".into()));
    contract.check_reply("POST", "/v1/approvals/{id}/approve", e.status, &e.to_json("req_x"));
}

#[test]
fn approvals_answer_as_the_contract_says() {
    let env = env();
    let submit = |key: &str| {
        let approval = NewApproval {
            turn_id: String::new(),
            idempotency_key: key.into(),
            kind: "write_file".into(),
            class: ActionClass::WriteFile,
            title: format!("写入 {key}.txt"),
            preview: "写入一个文件".into(),
            payload: json!({
                "root": env._dir.path(), "path": format!("{key}.txt"), "content": "hello", "base_hash": null,
            }),
            reasons: vec!["test".into()],
            origin: "api:test".into(),
            ttl: chrono::Duration::hours(1),
        };
        ApprovalQueue::new(&env.ctx.app.db).submit(&approval, &now()).unwrap().id().to_string()
    };
    let (yes, no) = (submit("contract-yes"), submit("contract-no"));
    let (addr, shutdown) = start(&env, Some(TOKEN.into()), 1000);
    let client = Client { addr, contract: Contract::load() };
    let list = client.expect(200, "GET", "/v1/approvals", "", "");
    assert_eq!(list["approvals"].as_array().map(Vec::len), Some(2));
    client.expect(200, "GET", "/v1/approvals/{id}", &yes, "");
    let done = client.expect(200, "POST", "/v1/approvals/{id}/approve", &yes, "{}");
    assert_eq!(done["outcome"], "executed");
    client.expect(200, "POST", "/v1/approvals/{id}/deny", &no, "{}");
    for (action, id) in [("approve", &yes), ("approve", &no), ("deny", &no)] {
        client.expect(409, "POST", &format!("/v1/approvals/{{id}}/{action}"), id, "{}");
    }
    for id in [&yes, &no] {
        client.expect(200, "GET", "/v1/approvals/{id}", id, "");
    }
    client.expect(404, "GET", "/v1/approvals/{id}", "apr_nope", "");
    shutdown.store(true, Ordering::SeqCst);
}

#[test]
fn only_a_request_that_did_nothing_is_retryable() {
    let env = env();
    let (addr, shutdown) = start(&env, None, 1);
    let mut limited = None;
    // The window is a second long and may turn over between two requests.
    for _ in 0..20 {
        let (status, _, text) = raw(addr, "GET", "/v1/health", &[], "");
        if status == 429 {
            limited = Some(serde_json::from_str::<Value>(&text).unwrap());
            break;
        }
    }
    let limited = limited.expect("one request a second was not enforced");
    Contract::load().check_reply("GET", "/v1/health", 429, &limited);
    assert_eq!(limited["error"]["retryable"], true);
    for e in [ApiError::conflict("x"), ApiError::internal("x"), ApiError::misconfigured("x")] {
        assert_eq!(e.to_json("req_x")["error"]["retryable"], false, "{}", e.code);
    }
    shutdown.store(true, Ordering::SeqCst);
}
