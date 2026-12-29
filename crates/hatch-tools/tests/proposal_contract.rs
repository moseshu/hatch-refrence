//! T09: which built-in actions can be viewed, cancelled and revised while
//! they wait for approval, checked against the real tools and executors.
//!
//! Viewing and cancelling hold for every kind. Revising needs an executor
//! that can identify what a proposal acts on, and a tool definition still
//! trusted at the version proposed: today third-party calls (connectors
//! and MCP tools) and the on-device calendar have both. The Google calendar
//! does not: nothing says which account it is. Every other kind must refuse a
//! revision outright and keep its proposal; it is a known gap, not
//! support. A kind that gains a target moves from one list to the other
//! here.

use hatch_connectors::calendar::google::GoogleCalendar;
use hatch_connectors::mail::fixture::FileOutbox;
use hatch_core::{CancelToken, Error, Result};
use hatch_llm::ToolSpec;
use hatch_policy::{
    ActionClass, ApprovalQueue, ApprovalStatus, Cancelled, Gatekeeper, NewApproval, PolicyConfig,
    Revised, RevisionRefusal,
};
use hatch_store::{params, Db};
use hatch_office::office_registry;
use hatch_tools::builtin::{add_general_tools, GeneralTools};
use hatch_tools::ws_exec::FetchUrlExecutor;
use hatch_office::{CreateEventExecutor, CreateGoogleEventExecutor, SendEmailExecutor};
use hatch_tools::{
    cancel_pending, execute_approved, revise_pending, view_proposal, ActionExecutor,
    ConnectorCallExecutor, ConnectorTool, CreateJobExecutor, ExecContext, ExecutorRegistry,
    PlannedAction, Registry, RevisionCall, Tool, ToolContext, ToolOutput, Workspace,
    WriteFileExecutor, PAYLOAD_VERSION_KEY,
};
use serde_json::{json, Value};
use std::sync::Arc;

const DIGEST: &str = "digest-1";

/// A third-party tool behind a version-bound `mcp_call`.
struct ThirdParty;

impl Tool for ThirdParty {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp_stock_reserve".into(),
            description: "Reserve units of stock.".into(),
            parameters: json!({"type": "object", "properties": {"qty": {"type": "integer"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::ThirdPartyCall
    }
    fn subject(&self) -> String {
        hatch_policy::tool_subject(&hatch_policy::mcp_target("stock", "reserve"))
    }
    fn version(&self) -> String {
        hatch_policy::grants::mcp_version(DIGEST, 0)
    }
    fn plan(&self, _args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        Ok(PlannedAction { summary: "reserve".into(), ..Default::default() })
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid("runs via approval".into()))
    }
    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        Ok(Some(NewApproval {
            idempotency_key: format!("mcp:{args}"),
            kind: "mcp_call".into(),
            class: ActionClass::ThirdPartyCall,
            title: "reserve stock".into(),
            preview: args.to_string(),
            payload: json!({
                "server": "stock", "tool": "reserve", "arguments": args,
                PAYLOAD_VERSION_KEY: self.version(),
            }),
            reasons: vec![],
            origin: ctx.origin.clone(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        }))
    }
}

/// Stands in for an executor that must never be reached here, naming its
/// target from the payload fields it is given (none: it cannot).
struct Never(&'static str, &'static [&'static str]);

impl ActionExecutor for Never {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        let _ = payload;
        hatch_tools::WriteTarget::Unclear
    }

    fn kind(&self) -> &'static str {
        self.0
    }
    fn correction_target(&self, payload: &Value) -> Option<Vec<String>> {
        if self.1.is_empty() {
            return None;
        }
        self.1.iter().map(|f| payload.get(*f)?.as_str().map(String::from)).collect()
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        panic!("{} must not run", self.0)
    }
}

struct Setup {
    db: Db,
    dir: tempfile::TempDir,
    tools: Registry,
    exec: ExecutorRegistry,
    gate: Gatekeeper,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("notes.txt"), "old line\n").unwrap();
    let tools = add_general_tools(
        office_registry(),
        &GeneralTools {
            workspace: Some(Workspace::new(&ws).unwrap()),
            web_fetch: true,
            search_backend: Some("search".into()),
            max_command_timeout_secs: 60,
        },
    )
    .with(Arc::new(ConnectorTool {
        connector: "stock".into(),
        op: "reserve".into(),
        description: "Reserve units of stock".into(),
        parameters: json!({"type": "object", "properties": {"qty": {"type": "integer"}}}),
        read_only: false,
    }))
    .with(Arc::new(ThirdParty));
    let outbox = FileOutbox::new(&dir.path().join("outbox"), "alex@corp.example").unwrap();
    let exec = ExecutorRegistry::new()
        .with(Arc::new(SendEmailExecutor::new(Arc::new(outbox), "alex@corp.example")))
        .with(Arc::new(CreateEventExecutor))
        .with(Arc::new(CreateGoogleEventExecutor::new(Arc::new(GoogleCalendar::new(
            dir.path().join("no-such-cli"),
            "alex@corp.example",
        )))))
        .with(Arc::new(WriteFileExecutor))
        .with(Arc::new(FetchUrlExecutor { limits: Default::default() }))
        .with(Arc::new(CreateJobExecutor::new(vec!["agent_prompt".into()])))
        .with(Arc::new(ConnectorCallExecutor::new(dir.path())))
        // A real sandbox, search service or server is not needed to be
        // refused before reaching one.
        .with(Arc::new(Never("exec_command", &[])))
        .with(Arc::new(Never("web_search", &[])))
        .with(Arc::new(Never("mcp_call", &["server", "tool"])));
    let db = Db::open_in_memory().unwrap();
    trust(&db, "trusted");
    Setup { db, dir, tools, exec, gate: Gatekeeper::new(PolicyConfig::default()) }
}

fn trust(db: &Db, state: &str) {
    db.conn()
        .execute(
            "INSERT OR REPLACE INTO mcp_tool_trust(server, tool, state, epoch, trusted_digest, updated_at) \
             VALUES('stock', 'reserve', ?1, 0, ?2, '2026-12-01T00:00:00Z')",
            params![state, DIGEST],
        )
        .unwrap();
}

fn ctx(db: &Db) -> ToolContext<'_> {
    ToolContext {
        turn_id: "turn-1".into(),
        db,
        now: hatch_core::time::now(),
        tz: chrono_tz::UTC,
        user_email: "alex@corp.example".into(),
        user_name: "Alex".into(),
        origin: "chat:s1".into(),
        tainted: false,
        call_id: "c1".into(),
        cancel: CancelToken::new(),
        intent_review: None,
    }
}

/// Queue the proposal `tool` makes of `args`, as waiting for the user
/// (whether a class may run unasked is not what is tested here).
fn pending(s: &Setup, tool: &str, args: &Value) -> String {
    let ctx = ctx(&s.db);
    let mut a = s
        .tools
        .get(tool)
        .unwrap_or_else(|| panic!("{tool} is registered"))
        .to_approval(args, &ctx)
        .unwrap()
        .unwrap_or_else(|| panic!("{tool} proposes"));
    a.turn_id = ctx.turn_id.clone();
    ApprovalQueue::new(&s.db).submit(&a, &ctx.now).unwrap().id().to_string()
}

fn revise(s: &Setup, id: &str, tool: &str, args: &Value) -> Result<Revised> {
    revise_pending(
        &s.tools,
        &s.exec,
        &s.gate,
        &ctx(&s.db),
        &RevisionCall { approval_id: id, expected_version: 1, request_id: "r1", tool, arguments: args },
    )
}

/// `id` is visible in full, can be withdrawn, and never runs afterwards.
fn viewed_and_cancelled(s: &Setup, id: &str, version: i64, case: &str) {
    let ctx = ctx(&s.db);
    let q = ApprovalQueue::new(&s.db);
    let v = view_proposal(&ctx, id).unwrap().expect(case);
    assert_eq!((v.version, v.outcome, v.payload_intact), (version, "waiting", true), "{case}");
    assert!(!v.approval.preview.is_empty(), "{case}");
    assert_eq!(cancel_pending(&ctx, id, version).unwrap(), Cancelled::Done, "{case}");
    assert!(q.decide(id, true, "late", &ctx.now).is_err(), "{case}");
    assert!(execute_approved(&s.db, &s.exec, id, &ctx.now).is_err(), "{case}");
    let status = hatch_policy::ActionLedger::new(&s.db).status(&v.approval.idempotency_key).unwrap();
    assert_eq!(status, None, "{case}: never attempted");
}

#[test]
fn a_kind_without_an_identifiable_target_refuses_revision_and_keeps_its_proposal() {
    let cases = [
        (
            "send_email",
            "propose_email",
            json!({"to": ["sam@corp.example"], "subject": "Plan", "body": "Draft one."}),
            json!({"to": ["sam@corp.example"], "subject": "Plan", "body": "Draft two."}),
        ),
        (
            "create_google_event",
            "propose_event",
            json!({"title": "Review", "start": "2027-01-05 15:00", "calendar": "google"}),
            json!({"title": "Review", "start": "2027-01-05 16:00", "calendar": "google"}),
        ),
        (
            "write_file",
            "fs_write",
            json!({"path": "a.txt", "content": "one"}),
            json!({"path": "a.txt", "content": "two"}),
        ),
        (
            "write_file",
            "fs_edit",
            json!({"path": "notes.txt", "old_text": "old", "new_text": "new"}),
            json!({"path": "notes.txt", "old_text": "old", "new_text": "newer"}),
        ),
        ("exec_command", "shell_run", json!({"command": "echo one"}), json!({"command": "echo two"})),
        (
            "fetch_url",
            "web_fetch",
            json!({"url": "https://example.com/a"}),
            json!({"url": "https://example.com/b"}),
        ),
        ("web_search", "web_search", json!({"query": "one"}), json!({"query": "two"})),
        (
            "create_job",
            "schedule_create",
            json!({"name": "digest", "schedule": "daily 08:30", "prompt": "Summarize."}),
            json!({"name": "digest", "schedule": "daily 09:30", "prompt": "Summarize."}),
        ),
    ];
    for (kind, tool, old, new) in cases {
        let s = setup();
        let case = format!("{tool} → {kind}");
        let q = ApprovalQueue::new(&s.db);
        let id = pending(&s, tool, &old);
        let before = q.get(&id).unwrap();
        assert_eq!(before.kind, kind, "{case}");
        let r = revise(&s, &id, tool, &new).unwrap();
        assert!(matches!(r, Revised::Refused(RevisionRefusal::NotRevisable(_))), "{case}: {r:?}");
        let after = q.get(&id).unwrap();
        assert_eq!((after.status, &after.payload), (ApprovalStatus::Pending, &before.payload), "{case}");
        assert_eq!(q.list(None).unwrap().len(), 1, "{case}");
        viewed_and_cancelled(&s, &id, 1, &case);
        // Nothing reached the outside on the way.
        assert!(!s.dir.path().join("ws/a.txt").exists(), "{case}");
        assert_eq!(std::fs::read_to_string(s.dir.path().join("ws/notes.txt")).unwrap(), "old line\n", "{case}");
    }
}

#[test]
fn a_third_party_call_is_revised_in_place() {
    for tool in ["connector_stock_reserve", "mcp_stock_reserve"] {
        let s = setup();
        let id = pending(&s, tool, &json!({"qty": 200}));
        let Revised::Created { id: new, version, .. } = revise(&s, &id, tool, &json!({"qty": 150})).unwrap() else {
            panic!("{tool} is revised");
        };
        assert_eq!(version, 2, "{tool}");
        let v = view_proposal(&ctx(&s.db), &id).unwrap().unwrap();
        assert_eq!(v.latest_id, new, "{tool}");
        let changes = v.versions[1].changes.as_ref().unwrap();
        assert_eq!(changes.len(), 1, "{tool}: {changes:?}");
        assert_eq!(changes[0].path, "/arguments/qty", "{tool}");
        viewed_and_cancelled(&s, &new, 2, tool);
    }
}

/// The reference says which event is meant, so its title and time may both
/// change; the calendar it goes to may not.
#[test]
fn an_on_device_event_is_revised_in_place_but_never_moved_to_another_calendar() {
    let s = setup();
    let q = ApprovalQueue::new(&s.db);
    let id = pending(&s, "propose_event", &json!({"title": "Review", "start": "2027-01-05 15:00"}));
    // Another event at the very same time is not part of this.
    let other = pending(&s, "propose_event", &json!({"title": "Release", "start": "2027-01-05 15:00"}));
    let moved = json!({"title": "Review", "start": "2027-01-05 15:00", "calendar": "google"});
    let r = revise(&s, &id, "propose_event", &moved).unwrap();
    assert!(matches!(r, Revised::Refused(_)), "{r:?}");
    assert_eq!(q.get(&id).unwrap().status, ApprovalStatus::Pending);

    let changed = json!({"title": "Quarterly review", "start": "2027-01-05 16:00", "calendar": "local"});
    let Revised::Created { id: new, version, .. } = revise(&s, &id, "propose_event", &changed).unwrap() else {
        panic!("a local event is revised");
    };
    assert_eq!(version, 2);
    assert_eq!(q.get(&id).unwrap().status, ApprovalStatus::Invalidated);
    assert_eq!(q.get(&new).unwrap().payload["title"], "Quarterly review");
    assert_eq!(q.get(&other).unwrap().status, ApprovalStatus::Pending);
    viewed_and_cancelled(&s, &new, 2, "create_event");
}

#[test]
fn a_tool_version_no_longer_trusted_revises_nothing() {
    let s = setup();
    let id = pending(&s, "mcp_stock_reserve", &json!({"qty": 200}));
    trust(&s.db, "withdrawn");
    let r = revise(&s, &id, "mcp_stock_reserve", &json!({"qty": 150}));
    assert!(matches!(r, Err(Error::Denied(_))), "{r:?}");
    let q = ApprovalQueue::new(&s.db);
    assert_eq!(q.get(&id).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(q.successor_of(&id).unwrap(), None);
    // Withdrawing the proposal itself needs no trust in the tool.
    viewed_and_cancelled(&s, &id, 1, "withdrawn tool");
}
