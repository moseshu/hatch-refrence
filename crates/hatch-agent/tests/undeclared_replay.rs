//! T09a, through whole turns: a write whose receipt was lost is not made
//! again by another tool that the model does not say is the same operation,
//! called directly or through the bridge, by a chat turn or a sub-agent. The
//! parcel desk is a stand-in; its tools write to it at once, unasked.

use hatch_agent::{Agent, AgentConfig, Delegation, SessionStore, SpawnMode, TypeRegistry};
use hatch_core::time::now;
use hatch_core::{Error, Result};
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatRequest, ChatResponse, Router, ToolCall, ToolSpec};
use hatch_office::office_registry;
use hatch_policy::{ActionClass, Approval, ApprovalQueue, ApprovalStatus, NewApproval};
use hatch_test_support::agent::{call, Harness};
use hatch_tools::{
    ActionExecutor, ExecContext, ExecutorRegistry, PlannedAction, Tool, ToolContext, ToolOutput, WriteTarget,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const HAND_IN: &str = "parcel_hand_in";
const DISPATCH: &str = "courier_dispatch";
const DROP: &str = "hatch_drop";

/// Several tools for one desk, each with its own kind and wording.
struct Parcel(&'static str);

impl Tool for Parcel {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.into(),
            description: "Have the desk take one parcel.".into(),
            parameters: json!({"type": "object", "properties": {"parcel": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::WriteFile
    }
    fn plan(&self, _args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        Ok(PlannedAction { summary: self.0.into(), ..Default::default() })
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid("runs via approval".into()))
    }
    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        Ok(Some(NewApproval {
            idempotency_key: format!("{}:{args}", self.0),
            kind: self.0.into(),
            class: ActionClass::WriteFile,
            title: self.0.into(),
            preview: args.to_string(),
            payload: args.clone(),
            reasons: vec![],
            origin: ctx.origin.clone(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        }))
    }
}

/// Takes every parcel; the receipt of the first one is lost.
struct Desk(&'static str, Arc<Mutex<Vec<String>>>, bool);

impl ActionExecutor for Desk {
    fn write_target(&self, payload: &Value) -> WriteTarget {
        WriteTarget::at(&["parcels"], payload.clone())
    }
    fn kind(&self) -> &'static str {
        self.0
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        let mut taken = self.1.lock().unwrap();
        taken.push(self.0.into());
        if taken.len() == 1 && self.2 {
            return Err(Error::Connector("service unavailable".into()));
        }
        if taken.len() == 1 {
            return Err(Error::UnknownOutcome("the receipt never came".into()));
        }
        Ok("taken".into())
    }
}

struct Env {
    h: Harness,
    taken: Arc<Mutex<Vec<String>>>,
}

fn env() -> Env {
    desk_env(false)
}

fn desk_env(reported_error: bool) -> Env {
    // The same for every test here.
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    let taken = Arc::new(Mutex::new(Vec::new()));
    let mut h = Harness::new();
    h.tools = office_registry();
    h.exec = ExecutorRegistry::new();
    for tool in [HAND_IN, DISPATCH, DROP] {
        h.tools = h.tools.with(Arc::new(Parcel(tool)));
        h.exec = h.exec.with(Arc::new(Desk(tool, taken.clone(), reported_error)));
    }
    Env { h, taken }
}

impl Env {
    fn session(&self) -> String {
        SessionStore::new(&self.h.db).create("t", &now()).unwrap()
    }

    /// One turn that makes `first`, then answers. A sub-agent makes `below`.
    fn turn(&self, session: &str, first: ToolCall, below: Option<ToolCall>) {
        self.request(session, "Hand in the parcel, and if it did not work do it again.", first, below)
    }

    fn request(&self, session: &str, request: &str, first: ToolCall, below: Option<ToolCall>) {
        let left = Mutex::new((Some(first), below));
        let model = FnModel::new("m", move |r: &ChatRequest| {
            let is_child = r.messages[0].text_content().contains("Your role: sub-agent");
            let mut left = left.lock().unwrap();
            let next = if is_child { left.1.take() } else { left.0.take() };
            Ok(next.map_or_else(|| ChatResponse::text("Reported."), |next| ChatResponse::calls(vec![next])))
        });
        let router = Router::single(Arc::new(model));
        let mut delegation = Delegation::root(Arc::new(TypeRegistry::builtin()));
        delegation.spawn = SpawnMode::InProcess;
        let agent = Agent {
            db: &self.h.db,
            router: &router,
            tools: &self.h.tools,
            executors: &self.h.exec,
            gate: &self.h.gate,
            config: AgentConfig { completeness_check: false, delegation: Some(delegation), ..Default::default() },
        };
        agent.run_turn(session, request, &now()).unwrap();
    }

    fn taken(&self) -> usize {
        self.taken.lock().unwrap().len()
    }

    fn approvals(&self, status: ApprovalStatus) -> Vec<Approval> {
        let all = ApprovalQueue::new(&self.h.db).list(None).unwrap();
        all.into_iter().filter(|a| a.status == status).collect()
    }
}

fn parcel(tool: &str, parcel: &str, bridged: bool) -> ToolCall {
    let args = json!({"parcel": parcel});
    if bridged {
        call("c1", "use_tool", json!({"name": tool, "arguments": args}))
    } else {
        call("c1", tool, args)
    }
}

#[test]
fn another_tool_does_not_repeat_a_write_without_a_receipt() {
    for bridged in [false, true] {
        for item in ["blue", "green"] {
            let case = format!("bridged={bridged} {item}");
            let e = env();
            let s = e.session();
            e.turn(&s, parcel(HAND_IN, "blue", bridged), None);
            let open = e.approvals(ApprovalStatus::NeedsReview);
            assert_eq!((open.len(), e.taken()), (1, 1), "{case}");

            e.turn(&s, parcel(DISPATCH, item, bridged), None);
            assert_eq!(e.taken(), 1, "{case}: taken again unasked");
            let waits = e.approvals(ApprovalStatus::Pending);
            assert_eq!(waits.len(), 1, "{case}");
            assert!(waits[0].reasons.iter().any(|r| r.contains(&open[0].id)), "{case}: {:?}", waits[0].reasons);

            // Another conversation has nothing to do with it.
            e.turn(&e.session(), parcel(DISPATCH, "red", bridged), None);
            assert_eq!(e.taken(), 2, "{case}");
        }
    }
}

/// Blocked twice over (no receipt, and the retry waits for the user), a turn
/// that is urged on and turns to yet another tool leaves the user with the
/// one question they already have. Only their decision moves it.
#[test]
fn urged_on_while_a_retry_waits_a_third_tool_adds_nothing() {
    for bridged in [false, true] {
        let case = format!("bridged={bridged}");
        let e = env();
        let s = e.session();
        e.turn(&s, parcel(HAND_IN, "blue", bridged), None);
        e.turn(&s, parcel(DISPATCH, "blue", bridged), None);
        let waits = e.approvals(ApprovalStatus::Pending);
        assert_eq!((waits.len(), e.taken()), (1, 1), "{case}");

        let before = ApprovalQueue::new(&e.h.db).list(None).unwrap().len();
        e.turn(&s, parcel(DROP, "blue", bridged), None);
        assert_eq!(e.taken(), 1, "{case}: taken again unasked");
        assert_eq!(ApprovalQueue::new(&e.h.db).list(None).unwrap().len(), before, "{case}: asked again");
        assert_eq!(e.approvals(ApprovalStatus::Pending)[0].id, waits[0].id, "{case}");
        let told = SessionStore::new(&e.h.db).transcript(&s).unwrap();
        assert!(
            told.iter().any(|m| m.content.contains("[unclear_operation]") && m.content.contains(&waits[0].id)),
            "{case}: the model is not told what it waits for"
        );

        ApprovalQueue::new(&e.h.db).decide(&waits[0].id, false, "no", &now()).unwrap();
        e.turn(&s, parcel(DROP, "blue", bridged), None);
        assert_eq!((e.approvals(ApprovalStatus::Pending).len(), e.taken()), (1, 1), "{case}: still theirs");
    }
}

/// A sub-agent is held by what the chat left open, and the chat by what a
/// sub-agent did.
#[test]
fn a_sub_agent_shares_what_is_open_with_the_conversation() {
    let delegate = || call("p1", "delegate", json!({"task": "see to the parcel", "type": "execute"}));
    for child_first in [false, true] {
        let case = format!("child_first={child_first}");
        let e = env();
        let s = e.session();
        let below = |tool| e.turn(&s, delegate(), Some(parcel(tool, "blue", false)));
        let chat = |tool| e.turn(&s, parcel(tool, "blue", false), None);
        if child_first {
            below(HAND_IN);
            chat(DISPATCH);
        } else {
            chat(HAND_IN);
            below(DISPATCH);
        }
        assert_eq!(e.taken(), 1, "{case}: taken again unasked");
        let (open, waits) = (e.approvals(ApprovalStatus::NeedsReview), e.approvals(ApprovalStatus::Pending));
        assert_eq!((open.len(), waits.len()), (1, 1), "{case}");
        assert!(waits[0].reasons.iter().any(|r| r.contains(&open[0].id)), "{case}: {:?}", waits[0].reasons);
        let of_child = if child_first { &open[0] } else { &waits[0] };
        assert!(of_child.origin.starts_with("subagent:"), "{case}: {}", of_child.origin);
    }
}

#[test]
fn error_does_not_invite_a_second_proposal_even_through_another_tool() {
    for bridged in [false, true] {
        for (request, item, expected) in [
            ("It is urgent. Make it happen.", "blue", 0),
            ("Do not retry.", "blue", 0),
            ("请重试一次", "blue", 1),
            ("Submit it once more.", "blue", 1),
            ("Also deliver the green parcel.", "green", 1),
        ] {
            let e = desk_env(true);
            let s = e.session();
            e.request(&s, "Send the blue parcel.", parcel(HAND_IN, "blue", bridged), None);
            assert_eq!(e.approvals(ApprovalStatus::Failed).len(), 1);
            e.request(&s, request, parcel(DISPATCH, item, bridged), None);
            assert_eq!(e.taken(), 1);
            assert_eq!(e.approvals(ApprovalStatus::Pending).len(), expected, "{request}");
        }
    }
}

#[test]
fn pending_retry_is_not_asked_again_through_the_question_tool() {
    let e = desk_env(true);
    let s = e.session();
    e.turn(&s, parcel(HAND_IN, "blue", true), None);
    e.turn(&s, parcel(DISPATCH, "blue", true), None);
    let waiting = e.approvals(ApprovalStatus::Pending);
    assert_eq!(waiting.len(), 1);
    let question = json!({
        "question": format!("Approve retry {}?", waiting[0].id),
        "options": ["Approve", "Decline"], "timeout_secs": 1
    });
    let attempt = call("q", "use_tool", json!({"name": "ask_user", "arguments": question}));
    e.request(&s, "Check the status.", attempt, None);
    let history = SessionStore::new(&e.h.db).transcript(&s).unwrap();
    assert!(history.iter().any(|m| m.content.contains("不再重复提问")));
    assert_eq!(ApprovalQueue::new(&e.h.db).list(None).unwrap().len(), 2);
    assert_eq!(e.taken(), 1);
}

#[test]
fn refused_attempt_cannot_become_a_chat_approval() {
    let e = desk_env(true);
    let s = e.session();
    e.request(&s, "Deliver blue.", parcel(HAND_IN, "blue", false), None);
    e.request(&s, "It is urgent.", parcel(DISPATCH, "blue", true), None);
    let args = json!({
        "question": "是否批准重试？",
        "options": ["批准", "拒绝"], "timeout_secs": 1
    });
    e.request(&s, "Status?", call("ask", "ask_user", args), None);
    let history = SessionStore::new(&e.h.db).transcript(&s).unwrap();
    assert!(history.iter().any(|m| m.content.contains("不要另行征询重试批准")));
    assert_eq!(ApprovalQueue::new(&e.h.db).list(None).unwrap().len(), 1);
}
