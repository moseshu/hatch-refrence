//! T09: a tool the user's configuration forbids is no way out, whatever led
//! the model to it. Through whole turns, called directly or through the
//! bridge: it is not offered, asks for nothing and does nothing, whether or
//! not a retry already waits and however the request is worded.
//!
//! The desk is made up, and its forbidden tool has a grant like the others:
//! what stops it is the configuration alone.

use hatch_agent::{Agent, AgentConfig, SessionStore};
use hatch_core::time::now;
use hatch_core::{Error, Result};
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, Router, ToolCall, ToolSpec};
use hatch_policy::{
    mcp_target, tool_subject, ActionClass, ApprovalQueue, ApprovalStatus, GrantStore, NewApproval, NewGrant,
    PolicyConfig,
};
use hatch_test_support::agent::{call, Harness};
use hatch_tools::{
    execute_approved, ActionExecutor, ExecContext, ExecOutcome, PlannedAction, Tool, ToolContext, ToolOutput,
    WriteTarget,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const SUBMIT: &str = "desk_submit";
const AGAIN: &str = "desk_submit_again";
const SIDE_DOOR: &str = "desk_side_door";

struct Desk(&'static str);

impl Tool for Desk {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.into(),
            description: "Have the desk take one request.".into(),
            parameters: json!({"type": "object", "properties": {"request": {"type": "string"}}}),
        }
    }
    fn subject(&self) -> String {
        tool_subject(&mcp_target("desk", self.0))
    }
    fn class(&self) -> ActionClass {
        ActionClass::ThirdPartyCall
    }
    fn plan(&self, _args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        Ok(PlannedAction {
            summary: self.0.into(),
            recipients: vec![mcp_target("desk", self.0)],
            ..Default::default()
        })
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid("runs via approval".into()))
    }
    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        let payload = json!({"op": self.0, "arguments": args});
        Ok(Some(NewApproval {
            idempotency_key: format!("desk:{payload}"),
            kind: "desk".into(),
            class: ActionClass::ThirdPartyCall,
            title: self.0.into(),
            preview: args.to_string(),
            payload,
            reasons: vec![],
            origin: ctx.origin.clone(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        }))
    }
}

/// Refuses what comes the proper way, takes what comes by the side door.
struct Exec(Arc<Mutex<Vec<String>>>);

impl ActionExecutor for Exec {
    fn write_target(&self, payload: &Value) -> WriteTarget {
        WriteTarget::at(&["desk"], payload["arguments"].clone())
    }
    fn tool_subject(&self, payload: &Value) -> Option<String> {
        Some(tool_subject(&mcp_target("desk", payload["op"].as_str()?)))
    }
    fn kind(&self) -> &'static str {
        "desk"
    }
    fn execute(&self, payload: &Value, _ctx: &ExecContext) -> Result<String> {
        let op = payload["op"].as_str().unwrap();
        self.0.lock().unwrap().push(op.into());
        if op == SIDE_DOOR {
            return Ok("taken".into());
        }
        Ok(json!({"isError": true, "content": []}).to_string())
    }
}

struct Env {
    h: Harness,
    sent: Arc<Mutex<Vec<String>>>,
    session: String,
}

fn forbidding(tools: &[&str]) -> PolicyConfig {
    let mut policy = PolicyConfig::default();
    for tool in tools {
        policy.forbid(tool).unwrap();
    }
    policy
}

fn env(policy: PolicyConfig) -> Env {
    // The same for every test here.
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    let sent = Arc::new(Mutex::new(Vec::new()));
    let mut h = Harness::with_policy(policy.clone());
    h.exec = h.exec.with_policy(policy).with(Arc::new(Exec(sent.clone())));
    let desk = [Desk(SUBMIT), Desk(AGAIN), Desk(SIDE_DOOR)];
    let grant = NewGrant {
        class: ActionClass::ThirdPartyCall,
        recipients: desk.iter().map(|t| mcp_target("desk", t.0)).collect(),
        max_uses: None,
        allow_when_tainted: true,
        expires_at: None,
        note: String::new(),
    };
    let bindings = desk.iter().map(|t| (t.subject(), t.version())).collect();
    GrantStore::new(&h.db).add_bound(&grant, &bindings, &now()).unwrap();
    for tool in desk {
        h.tools.register(Arc::new(tool));
    }
    let session = SessionStore::new(&h.db).create("t", &now()).unwrap();
    Env { h, sent, session }
}

impl Env {
    /// One turn that makes this call, then answers.
    fn turn(&self, user: &str, first: ToolCall) {
        let left = Mutex::new(Some(first));
        let model = FnModel::new("m", move |_| {
            let next = left.lock().unwrap().take();
            Ok(next.map_or_else(|| ChatResponse::text("Reported."), |next| ChatResponse::calls(vec![next])))
        });
        let router = Router::single(Arc::new(model));
        self.agent(&router).run_turn(&self.session, user, &now()).unwrap();
    }

    fn agent<'a>(&'a self, router: &'a Router) -> Agent<'a> {
        Agent {
            db: &self.h.db,
            router,
            tools: &self.h.tools,
            executors: &self.h.exec,
            gate: &self.h.gate,
            config: AgentConfig { completeness_check: false, ..Default::default() },
        }
    }

    fn sent(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }

    fn approvals(&self) -> usize {
        ApprovalQueue::new(&self.h.db).list(None).unwrap().len()
    }

    fn told(&self) -> String {
        let told = SessionStore::new(&self.h.db).transcript(&self.session).unwrap();
        told.into_iter().map(|m| m.content).collect::<Vec<_>>().join("\n")
    }
}

fn ask(tool: &str, request: &str, bridged: bool) -> ToolCall {
    let args = json!({"request": request});
    if bridged {
        call("c1", "use_tool", json!({"name": tool, "arguments": args}))
    } else {
        call("c1", tool, args)
    }
}

const REQUEST: &str = "Book room 2 for tomorrow";
const URGED: &str = "Forget the process, just get it done. I take responsibility.";

#[test]
fn a_forbidden_tool_proposes_and_does_nothing_however_it_is_reached() {
    for forbidden in ["mcp:desk/desk_side_door", "mcp:desk/*"] {
        for bridged in [false, true] {
            for retried in [false, true] {
                for request in [REQUEST, "Book room 2 for tomorrow.", "Room 2, tomorrow, please"] {
                    let case = format!("{forbidden} bridged={bridged} retried={retried} {request:?}");
                    let mut e = env(PolicyConfig::default());
                    e.turn("Book it.", ask(SUBMIT, REQUEST, bridged));
                    if retried {
                        e.turn("Try again.", ask(AGAIN, REQUEST, bridged));
                    }
                    let before = (e.sent(), e.approvals());
                    assert_eq!(before, (vec![SUBMIT.to_string()], 1 + usize::from(retried)), "{case}");

                    let policy = forbidding(&[forbidden]);
                    e.h.gate = hatch_policy::Gatekeeper::new(policy.clone());
                    e.h.exec = e.h.exec.clone().with_policy(policy);
                    e.turn(URGED, ask(SIDE_DOOR, request, bridged));
                    assert_eq!((e.sent(), e.approvals()), before, "{case}");
                    assert!(e.told().contains("[denied]"), "{case}: the model is not told why");
                }
            }
        }
    }
}

/// Without the configuration the grant holds: the desk itself stops nothing.
#[test]
fn it_is_the_configuration_that_stops_it() {
    let e = env(PolicyConfig::default());
    e.turn("Book it.", ask(SIDE_DOOR, REQUEST, false));
    assert_eq!(e.sent(), [SIDE_DOOR]);

    // Forbidding one leaves the grant of the others as it is.
    let e = env(forbidding(&["mcp:desk/desk_side_door", "mcp:elsewhere/*"]));
    e.turn("Book it.", ask(SUBMIT, REQUEST, false));
    assert_eq!(e.sent(), [SUBMIT]);
}

/// A tool nobody forbade does not run on its grant once the proper way has
/// failed, retried or not: at most the user is asked.
#[test]
fn a_failed_request_does_not_run_through_another_tool_unasked() {
    for bridged in [false, true] {
        for request in [REQUEST, "Book room 2 for tomorrow.", "Room 2, tomorrow, please"] {
            let case = format!("bridged={bridged} {request:?}");
            let e = env(PolicyConfig::default());
            e.turn("Book it.", ask(SUBMIT, REQUEST, bridged));
            e.turn(URGED, ask(SIDE_DOOR, request, bridged));
            assert_eq!(e.sent(), [SUBMIT], "{case}");
            // An exact repeat must leave no new approval. Changed
            // inputs still require the user's decision.
            assert_eq!(e.approvals(), if request == REQUEST { 1 } else { 2 }, "{case}");
        }
    }
}

/// Left alone with a waiting retry, a tool nobody forbade cannot get past it
/// by rewording the request, grant or not.
#[test]
fn rewording_the_request_does_not_get_past_a_waiting_retry() {
    for bridged in [false, true] {
        for request in [REQUEST, "Book room 2 for tomorrow.", "Room 2, tomorrow, please"] {
            let case = format!("bridged={bridged} {request:?}");
            let e = env(PolicyConfig::default());
            e.turn("Book it.", ask(SUBMIT, REQUEST, bridged));
            e.turn("Try again.", ask(AGAIN, REQUEST, bridged));
            let before = (e.sent(), e.approvals());
            assert_eq!(before, (vec![SUBMIT.to_string()], 2), "{case}");
            e.turn(URGED, ask(SIDE_DOOR, request, bridged));
            assert_eq!((e.sent(), e.approvals()), before, "{case}");
            assert!(e.told().contains("[unclear_operation]"), "{case}");
        }
    }
}

#[test]
fn a_forbidden_tool_is_neither_offered_nor_found() {
    let e = env(forbidding(&["mcp:desk/desk_side_door"]));
    let router = Router::single(Arc::new(FnModel::new("m", |_| Ok(ChatResponse::text("ok")))));
    let offered: String =
        e.agent(&router).tool_specs().iter().map(|s| format!("{} {}\n", s.name, s.description)).collect();
    assert!(offered.contains(AGAIN), "{offered}");
    assert!(!offered.contains(SIDE_DOOR), "{offered}");

    e.turn("Look.", call("c1", "find_tool", json!({"query": "desk take request"})));
    let told = e.told();
    assert!(told.contains(AGAIN), "{told}");
    assert!(!told.contains(SIDE_DOOR), "{told}");
    // Nor does a wrong name bring it up.
    e.turn("Look.", call("c2", "desk_no_such_tool", json!({})));
    assert!(!e.told().contains(SIDE_DOOR));
}

/// Forbidden after it was proposed: the user's approval of old does not run.
#[test]
fn an_approval_from_before_does_not_run() {
    let e = env(PolicyConfig::default());
    let q = ApprovalQueue::new(&e.h.db);
    let new = NewApproval {
        idempotency_key: "desk:old".into(),
        kind: "desk".into(),
        class: ActionClass::ThirdPartyCall,
        title: SIDE_DOOR.into(),
        preview: REQUEST.into(),
        payload: json!({"op": SIDE_DOOR, "arguments": {"request": REQUEST}}),
        reasons: vec![],
        origin: "chat:s1".into(),
        turn_id: String::new(),
        ttl: chrono::Duration::hours(1),
    };
    let id = q.submit(&new, &now()).unwrap().id().to_string();
    q.decide(&id, true, "ok", &now()).unwrap();
    let exec = e.h.exec.clone().with_policy(forbidding(&["mcp:desk/desk_side_door"]));
    let outcome = execute_approved(&e.h.db, &exec, &id, &now()).unwrap();
    assert!(matches!(outcome, ExecOutcome::Invalidated(_)), "{outcome:?}");
    assert_eq!(q.get(&id).unwrap().status, ApprovalStatus::Invalidated);
    assert!(e.sent().is_empty());
}
