//! The model's control over its own proposals (T09): one call to view,
//! revise or cancel, made directly or through the bridge, end to end
//! through the agent loop. The actions are stand-ins: an inventory
//! reservation through a connector, and events that share a time.
//!
//! What must hold: the change replaces exactly the proposal it names and
//! nothing that merely looks like it; the connector receives business
//! arguments only; nothing runs without the user; and with the protocol
//! off, the call is unknown and changes nothing.

use hatch_agent::{Agent, AgentConfig, SessionStore, StopReason, TurnReport};
use hatch_core::time::{now, parse_rfc3339, Timestamp};
use hatch_core::{CancelToken, Result};
use hatch_llm::{ChatResponse, Role, ToolCall};
use hatch_plan::{
    pending_plan_approval, PlanApproveExecutor, PlanStep, PlanStore, RiskLevel, StepStatus,
};
use hatch_policy::{Approval, ApprovalQueue, ApprovalStatus};
use hatch_test_support::agent::{call, model, Harness};
use hatch_office::office_registry;
use hatch_tools::control::{PROPOSAL_CONTROL_ENV, PROPOSAL_TOOL};
use hatch_tools::operation::{SEPARATE_FROM_ARG, SEPARATE_OPERATIONS_ENV};
use hatch_office::CreateEventExecutor;
use hatch_tools::{
    dispatch_call_with_facts, execute_approved, ActionExecutor, ConnectorTool, DispatchOutcome,
    ExecContext, ExecOutcome, ExecutorRegistry, IntentGateMode, IntentJudge, IntentJudgeInput,
    IntentJudgement, IntentReview, IntentVerdict, ToolContext,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const RESERVE: &str = "connector_stock_reserve";

// The switches are read from the environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Hold the environment with the control protocol `on` or off.
fn protocol(on: bool) -> MutexGuard<'static, ()> {
    let g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    std::env::set_var(SEPARATE_OPERATIONS_ENV, "1");
    std::env::set_var(PROPOSAL_CONTROL_ENV, if on { "1" } else { "off" });
    g
}

struct Recording(Arc<Mutex<Vec<Value>>>);

impl ActionExecutor for Recording {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["connector", payload["connector"].as_str().unwrap_or("")], payload["arguments"].clone())
    }

    fn kind(&self) -> &'static str {
        "connector_call"
    }
    fn correction_target(&self, payload: &Value) -> Option<Vec<String>> {
        let connector = payload.get("connector")?.as_str()?;
        let op = payload.get("op")?.as_str()?;
        Some(vec!["connector_call".into(), connector.into(), op.into()])
    }
    fn execute(&self, payload: &Value, _ctx: &ExecContext) -> Result<String> {
        self.0.lock().unwrap().push(payload["arguments"].clone());
        Ok("reserved".into())
    }
}

fn harness() -> (Harness, Arc<Mutex<Vec<Value>>>) {
    let mut h = Harness::new();
    h.tools = office_registry().with(Arc::new(ConnectorTool {
        connector: "stock".into(),
        op: "reserve".into(),
        description: "Reserve units of stock".into(),
        parameters: json!({"type": "object", "properties": {"qty": {"type": "integer", "minimum": 1}}}),
        read_only: false,
    }));
    let done = Arc::new(Mutex::new(Vec::new()));
    h.exec = ExecutorRegistry::new()
        .with(Arc::new(PlanApproveExecutor::new("test")))
        .with(Arc::new(CreateEventExecutor))
        .with(Arc::new(Recording(done.clone())));
    (h, done)
}

fn quiet() -> AgentConfig {
    AgentConfig { completeness_check: false, ..Default::default() }
}

fn session(h: &Harness) -> String {
    SessionStore::new(&h.db).create("t", &now()).unwrap()
}

/// The approval id a tool result names first.
fn first_id(text: &str) -> String {
    let at = text.find("apr_").unwrap_or_else(|| panic!("no approval in: {text}"));
    text[at..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect()
}

type Step = Box<dyn Fn(&[String]) -> ToolCall + Send + Sync>;

/// A step whose call may depend on this turn's earlier results.
fn step(f: impl Fn(&[String]) -> ToolCall + Send + Sync + 'static) -> Step {
    Box::new(f)
}

/// One turn making `steps` in order, one call each, then answering.
fn turn(h: &Harness, session: &str, steps: Vec<Step>, config: AgentConfig) -> TurnReport {
    turn_at(h, session, "从 A 仓库预留 200 件。", &now(), steps, config)
}

/// [`turn`], for what the user `said` at a given time.
fn turn_at(
    h: &Harness,
    session: &str,
    said: &str,
    at: &Timestamp,
    steps: Vec<Step>,
    config: AgentConfig,
) -> TurnReport {
    // Once it has answered, a reminder from the runtime gets the same answer.
    let answered = AtomicBool::new(false);
    let (router, _) = model(move |req| {
        let mut results: Vec<String> = req
            .messages
            .iter()
            .rev()
            .take_while(|m| m.role != Role::User)
            .filter(|m| m.role == Role::Tool)
            .map(|m| m.text_content())
            .collect();
        results.reverse();
        match steps.get(results.len()) {
            Some(next) if !answered.load(Ordering::SeqCst) => ChatResponse::calls(vec![next(&results)]),
            _ => {
                answered.store(true, Ordering::SeqCst);
                ChatResponse::text("好了。")
            }
        }
    });
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config,
    };
    agent.run_turn(session, said, at).unwrap()
}

fn made(id: &str, bridged: bool, tool: &str, args: Value) -> ToolCall {
    if bridged {
        call(id, "use_tool", json!({"name": tool, "arguments": args}))
    } else {
        call(id, tool, args)
    }
}

fn reserve(id: &'static str, qty: i64) -> Step {
    step(move |_| call(id, RESERVE, json!({"qty": qty})))
}

fn revise_args(approval: &str, version: i64, tool: &str, arguments: Value) -> Value {
    json!({
        "action": "revise", "approval_id": approval, "expected_version": version,
        "tool": tool, "arguments": arguments,
    })
}

fn cancel_args(approval: &str, version: i64) -> Value {
    json!({"action": "cancel", "approval_id": approval, "expected_version": version})
}

/// The latest result for `call_id` in `session`.
fn result(h: &Harness, session: &str, call_id: &str) -> String {
    SessionStore::new(&h.db)
        .transcript(session)
        .unwrap()
        .into_iter()
        .rev()
        .find(|r| r.tool_call_id.as_deref() == Some(call_id))
        .map(|r| r.content)
        .unwrap_or_default()
}

fn status(h: &Harness, id: &str) -> ApprovalStatus {
    ApprovalQueue::new(&h.db).get(id).unwrap().status
}

fn pending(h: &Harness) -> Vec<Approval> {
    ApprovalQueue::new(&h.db).list(Some(ApprovalStatus::Pending)).unwrap()
}

/// The trusted context of the turn that proposed `approval_id`.
fn scope_of<'a>(h: &'a Harness, approval_id: &str) -> ToolContext<'a> {
    let a = ApprovalQueue::new(&h.db).get(approval_id).unwrap();
    ToolContext {
        turn_id: a.turn_id,
        db: &h.db,
        now: now(),
        tz: chrono_tz::Asia::Shanghai,
        user_email: "alex@corp.example".into(),
        user_name: "Alex".into(),
        origin: a.origin,
        tainted: false,
        call_id: "control".into(),
        cancel: CancelToken::new(),
        intent_review: None,
    }
}

#[test]
fn a_change_in_the_same_turn_replaces_the_one_it_names_and_keeps_the_separate_one() {
    let _g = protocol(true);
    for bridged in [false, true] {
        let case = format!("bridged={bridged}");
        let (h, done) = harness();
        let s = session(&h);
        let r = turn(
            &h,
            &s,
            vec![
                reserve("a", 200),
                step(move |seen| {
                    let args = json!({"qty": 200, SEPARATE_FROM_ARG: first_id(&seen[0])});
                    made("b", bridged, RESERVE, args)
                }),
                step(move |seen| {
                    let args = revise_args(&first_id(&seen[0]), 1, RESERVE, json!({"qty": 150}));
                    made("c", bridged, PROPOSAL_TOOL, args)
                }),
            ],
            quiet(),
        );
        assert_eq!(r.stop, StopReason::Answered, "{case}");
        let a = first_id(&result(&h, &s, "a"));
        let b = first_id(&result(&h, &s, "b"));
        assert_ne!(a, b, "{case}");
        assert_eq!(status(&h, &a), ApprovalStatus::Invalidated, "{case}");
        // The turn reports what waits now: B and the new version of A.
        assert_eq!(r.approvals.len(), 2, "{case}: {:?}", r.approvals);
        assert!(r.approvals.contains(&b) && !r.approvals.contains(&a), "{case}");
        let a2 = r.approvals.iter().find(|id| **id != b).unwrap().clone();
        let reply = result(&h, &s, "c");
        assert!(reply.contains(&a2) && reply.contains("/arguments/qty"), "{case}: {reply}");
        assert_eq!(r.tool_calls.last().map(String::as_str), Some(PROPOSAL_TOOL), "{case}");
        assert!(done.lock().unwrap().is_empty(), "{case}: nothing runs unasked");

        // Approved, the new version runs once, with business arguments only.
        let q = ApprovalQueue::new(&h.db);
        let t = now();
        q.decide(&a2, true, "ok", &t).unwrap();
        let ran = execute_approved(&h.db, &h.exec, &a2, &t).unwrap();
        assert!(matches!(ran, ExecOutcome::Executed(_)), "{case}: {ran:?}");
        assert_eq!(*done.lock().unwrap(), vec![json!({"qty": 150})], "{case}");
        assert_eq!(status(&h, &b), ApprovalStatus::Pending, "{case}");
    }
}

#[test]
fn a_change_in_a_later_turn_withdraws_the_old_proposal_and_makes_a_new_one() {
    let _g = protocol(true);
    let (h, done) = harness();
    let s = session(&h);
    let a = turn(&h, &s, vec![reserve("a", 200)], quiet()).approvals[0].clone();
    let (a1, a2) = (a.clone(), a.clone());
    let r = turn(
        &h,
        &s,
        vec![
            step(move |_| call("r", PROPOSAL_TOOL, revise_args(&a1, 1, RESERVE, json!({"qty": 150})))),
            step(move |_| call("c", PROPOSAL_TOOL, cancel_args(&a2, 1))),
            reserve("n", 150),
        ],
        quiet(),
    );
    let refusal = result(&h, &s, "r");
    assert!(refusal.starts_with("ERROR: [other_turn]"), "{refusal}");
    let open = pending(&h);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].payload["arguments"], json!({"qty": 150}));
    assert_eq!(r.approvals, vec![open[0].id.clone()]);
    assert_eq!(status(&h, &a), ApprovalStatus::Invalidated);
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn a_stale_version_or_another_conversations_proposal_is_left_alone() {
    let _g = protocol(true);
    let (h, _) = harness();
    let (mine, theirs) = (session(&h), session(&h));
    let other = turn(&h, &theirs, vec![reserve("a", 70)], quiet()).approvals[0].clone();
    for (action, args) in [
        ("view", json!({"action": "view", "approval_id": other})),
        ("cancel", cancel_args(&other, 1)),
        ("revise", revise_args(&other, 1, RESERVE, json!({"qty": 1}))),
    ] {
        let forged = {
            let mut f = args.clone();
            f["approval_id"] = json!("apr_forged");
            f
        };
        turn(
            &h,
            &mine,
            vec![
                step(move |_| call("x", PROPOSAL_TOOL, args.clone())),
                step(move |_| call("y", PROPOSAL_TOOL, forged.clone())),
            ],
            quiet(),
        );
        let reply = result(&h, &mine, "x");
        assert!(reply.starts_with("ERROR: [unknown]"), "{action}: {reply}");
        // Nothing tells another's proposal from one that does not exist.
        assert_eq!(reply, result(&h, &mine, "y"), "{action}");
    }
    assert_eq!(status(&h, &other), ApprovalStatus::Pending);

    let r = turn(
        &h,
        &mine,
        vec![
            reserve("a", 200),
            step(|seen| call("b", PROPOSAL_TOOL, revise_args(&first_id(&seen[0]), 1, RESERVE, json!({"qty": 150})))),
            step(|seen| call("c", PROPOSAL_TOOL, cancel_args(&first_id(&seen[0]), 1))),
        ],
        quiet(),
    );
    let reply = result(&h, &mine, "c");
    assert!(reply.starts_with("ERROR: [stale_version]"), "{reply}");
    assert_eq!(status(&h, &r.approvals[0]), ApprovalStatus::Pending);
}

/// A look is always a fresh one: it is not an identical call to intercept,
/// and what it returns after a change is the changed state.
#[test]
fn viewing_again_after_a_change_shows_the_change() {
    let _g = protocol(true);
    let (h, _) = harness();
    let s = session(&h);
    let look = |id: &'static str| {
        step(move |seen| call(id, PROPOSAL_TOOL, json!({"action": "view", "approval_id": first_id(&seen[0])})))
    };
    let r = turn(
        &h,
        &s,
        vec![
            reserve("a", 200),
            look("v1"),
            step(|seen| call("c", PROPOSAL_TOOL, cancel_args(&first_id(&seen[0]), 1))),
            look("v2"),
        ],
        quiet(),
    );
    let before: Value = serde_json::from_str(&result(&h, &s, "v1")).unwrap();
    let after: Value = serde_json::from_str(&result(&h, &s, "v2")).unwrap();
    assert_eq!((&before["status"], &before["cancelled"]), (&json!("pending"), &json!(false)));
    assert_eq!(before["content"]["arguments"], json!({"qty": 200}));
    assert_eq!((&after["status"], &after["cancelled"]), (&json!("invalidated"), &json!(true)));
    assert_eq!(after["outcome"], json!("not_run"));
    // A withdrawn proposal is not one the user is asked to confirm.
    assert!(r.approvals.is_empty(), "{:?}", r.approvals);
}

#[test]
fn with_the_protocol_off_the_call_is_unknown_and_changes_nothing() {
    let (h, done) = harness();
    let s = session(&h);
    let names = |h: &Harness| -> Vec<String> {
        let (router, _) = model(|_| ChatResponse::text("好了。"));
        let agent = Agent {
            db: &h.db,
            router: &router,
            tools: &h.tools,
            executors: &h.exec,
            gate: &h.gate,
            config: quiet(),
        };
        agent.tool_specs().into_iter().map(|t| t.name).collect()
    };
    // A session that began with the protocol on goes on without it.
    let (a, with) = {
        let _g = protocol(true);
        (turn(&h, &s, vec![reserve("a", 200)], quiet()).approvals[0].clone(), names(&h))
    };
    let _g = protocol(false);
    let without = names(&h);
    assert!(!without.iter().any(|n| n == PROPOSAL_TOOL));
    // It is added last: every other tool keeps its place.
    assert_eq!(with[..with.len() - 1], without[..]);
    assert_eq!(with.last().map(String::as_str), Some(PROPOSAL_TOOL));
    for bridged in [false, true] {
        let id = a.clone();
        turn(&h, &s, vec![step(move |_| made("c", bridged, PROPOSAL_TOOL, cancel_args(&id, 1)))], quiet());
        let reply = result(&h, &s, "c");
        assert!(reply.contains("unknown tool"), "bridged={bridged}: {reply}");
        assert_eq!(status(&h, &a), ApprovalStatus::Pending, "bridged={bridged}");
    }
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn a_revision_is_no_way_to_a_tool_the_skill_does_not_allow() {
    let _g = protocol(true);
    for bridged in [false, true] {
        let (h, _) = harness();
        let s = session(&h);
        let a = turn(&h, &s, vec![reserve("a", 200)], quiet()).approvals[0].clone();
        let (r, c) = (a.clone(), a.clone());
        turn(
            &h,
            &s,
            vec![
                step(move |_| made("r", bridged, PROPOSAL_TOOL, revise_args(&r, 1, RESERVE, json!({"qty": 150})))),
                step(move |_| made("c", bridged, PROPOSAL_TOOL, cancel_args(&c, 1))),
            ],
            AgentConfig { skill_tools: Some(vec!["memory_search".into()]), ..quiet() },
        );
        let reply = result(&h, &s, "r");
        assert!(reply.starts_with("Skill restriction") && reply.contains(RESERVE), "{reply}");
        // Taking a proposal back needs no tool.
        assert_eq!(status(&h, &a), ApprovalStatus::Invalidated, "bridged={bridged}");
    }
}

#[test]
fn under_a_plan_a_step_is_not_revised_and_looking_is_not_drift() {
    let _g = protocol(true);
    let (h, done) = harness();
    let t = now();
    let store = PlanStore::new(&h.db);
    let plan = store
        .create(
            "整理库存",
            "库存就绪",
            "m",
            vec![PlanStep {
                id: "s1".into(),
                title: "reserve".into(),
                tool: RESERVE.into(),
                arguments: json!({"qty": 200}),
                files: vec![],
                expected: "reserved".into(),
                risk: RiskLevel::Low,
                status: StepStatus::Pending,
                output: String::new(),
                approval_id: None,
            }],
            false,
            &t,
        )
        .unwrap();
    let entry = pending_plan_approval(&h.db, &plan.id).unwrap().unwrap();
    ApprovalQueue::new(&h.db).decide(&entry.id, true, "ok", &t).unwrap();
    execute_approved(&h.db, &h.exec, &entry.id, &t).unwrap();
    let s = session(&h);
    let look = |id: &'static str| {
        step(move |seen| call(id, PROPOSAL_TOOL, json!({"action": "view", "approval_id": first_id(&seen[0])})))
    };
    let r = turn(
        &h,
        &s,
        vec![
            reserve("a", 200),
            look("v1"),
            look("v2"),
            look("v3"),
            step(|seen| call("r", PROPOSAL_TOOL, revise_args(&first_id(&seen[0]), 1, RESERVE, json!({"qty": 150})))),
        ],
        AgentConfig { plan_id: Some(plan.id.clone()), ..quiet() },
    );
    assert_eq!(r.stop, StopReason::Answered);
    let reply = result(&h, &s, "r");
    assert!(reply.contains("bound to a plan"), "{reply}");
    assert_eq!(status(&h, &r.approvals[0]), ApprovalStatus::Pending);
    assert_eq!(r.plan.unwrap().off_plan, Vec::<String>::new());
    assert!(done.lock().unwrap().is_empty());
}

/// A recorded batch replayed after a restart carries another call id, or
/// the same one: it finds the version it already made. A decision taken in
/// between is reported, never repeated.
#[test]
fn a_replayed_revision_finds_the_version_it_made() {
    let _g = protocol(true);
    let (h, done) = harness();
    let s = session(&h);
    let a = turn(&h, &s, vec![reserve("a", 200)], quiet()).approvals[0].clone();
    let ctx = scope_of(&h, &a);
    let ask = |id: &str| {
        let args = revise_args(&a, 1, RESERVE, json!({"qty": 150}));
        dispatch_call_with_facts(&h.tools, &h.exec, &h.gate, &call(id, PROPOSAL_TOOL, args), &ctx)
    };
    let (_, first) = ask("c1");
    assert_eq!((first.outcome, first.existed), (DispatchOutcome::PendingApproval, false));
    let new = first.approval_id.clone().unwrap();
    let (_, again) = ask("c2");
    assert_eq!((again.outcome, again.existed), (DispatchOutcome::PendingApproval, true));
    assert_eq!(again.approval_id.as_ref(), Some(&new));

    let q = ApprovalQueue::new(&h.db);
    let t = now();
    q.decide(&new, true, "ok", &t).unwrap();
    execute_approved(&h.db, &h.exec, &new, &t).unwrap();
    let (out, late) = ask("c1");
    assert_eq!(late.outcome, DispatchOutcome::AlreadyHandled(ApprovalStatus::Executed));
    assert!(!late.may_have_written() && !late.is_error(), "{late:?} {}", out.content);
    assert_eq!(*done.lock().unwrap(), vec![json!({"qty": 150})]);
    assert!(pending(&h).is_empty());
}

struct Refuses;

impl IntentJudge for Refuses {
    fn judge(&self, _: &IntentJudgeInput, _: &CancelToken) -> Result<IntentJudgement> {
        Ok(IntentJudgement { verdict: IntentVerdict::Deny, reason: "not asked for".into(), failure: None })
    }
    fn version(&self) -> &str {
        "refuses"
    }
}

#[test]
fn an_enforcing_intent_gate_judges_a_revision_like_any_proposal() {
    let _g = protocol(true);
    let (h, _) = harness();
    let s = session(&h);
    let a = turn(&h, &s, vec![reserve("a", 200)], quiet()).approvals[0].clone();
    let mut ctx = scope_of(&h, &a);
    ctx.intent_review = Some(IntentReview {
        judge: &Refuses,
        intent: "从 A 仓库预留 200 件。".into(),
        turn_id: ctx.turn_id.clone(),
        context_missing: false,
        mode: IntentGateMode::Enforce,
    });
    let args = revise_args(&a, 1, RESERVE, json!({"qty": 9000}));
    let (out, facts) =
        dispatch_call_with_facts(&h.tools, &h.exec, &h.gate, &call("c", PROPOSAL_TOOL, args), &ctx);
    assert_eq!(facts.outcome, DispatchOutcome::NotExecuted, "{}", out.content);
    assert_eq!(facts.error_kind.as_deref(), Some("denied"));
    assert_eq!(pending(&h).iter().map(|p| &p.id).collect::<Vec<_>>(), vec![&a]);
}

/// A caller without turns (a plan run, the MCP server) shares its origin
/// with others and has no proposals of its own to manage.
#[test]
fn a_caller_without_a_turn_has_no_control() {
    let _g = protocol(true);
    let (h, _) = harness();
    let s = session(&h);
    let a = turn(&h, &s, vec![reserve("a", 200)], quiet()).approvals[0].clone();
    let mut ctx = scope_of(&h, &a);
    ctx.turn_id = String::new();
    let (out, _) =
        dispatch_call_with_facts(&h.tools, &h.exec, &h.gate, &call("c", PROPOSAL_TOOL, cancel_args(&a, 1)), &ctx);
    assert!(out.content.contains("unknown tool"), "{}", out.content);
    assert_eq!(status(&h, &a), ApprovalStatus::Pending);
}

/// The counterexamples the title-and-time heuristic was built around, with
/// no heuristic: what is not named is kept, what is named is replaced.
#[test]
fn events_that_share_a_time_or_a_title_are_told_apart_by_reference_only() {
    let _g = protocol(true);
    let (h, _) = harness();
    let s = session(&h);
    let event = |id: &'static str, title: &'static str, calendar: &'static str| {
        step(move |_| {
            call(id, "propose_event", json!({"title": title, "start": "2027-01-05 09:00", "calendar": calendar}))
        })
    };
    // One title in two calendars, and a longer title at the same time.
    let r = turn(
        &h,
        &s,
        vec![
            event("a", "发布会", "local"),
            event("b", "发布会", "google"),
            event("c", "发布会直播提醒", "local"),
            step(|seen| {
                let args = json!({"title": "发布会", "start": "2027-01-05 10:00", "calendar": "local"});
                call("r", PROPOSAL_TOOL, revise_args(&first_id(&seen[0]), 1, "propose_event", args))
            }),
        ],
        quiet(),
    );
    let ids: Vec<String> = ["a", "b", "c"].iter().map(|c| first_id(&result(&h, &s, c))).collect();
    assert_eq!(status(&h, &ids[0]), ApprovalStatus::Invalidated, "{}", result(&h, &s, "r"));
    assert_eq!(status(&h, &ids[1]), ApprovalStatus::Pending);
    assert_eq!(status(&h, &ids[2]), ApprovalStatus::Pending);
    assert_eq!(r.approvals.len(), 3, "{:?}", r.approvals);

    // Moving one to another calendar is another action: it is withdrawn
    // and proposed there, and only by naming it.
    let (from, named) = (ids[2].clone(), ids[2].clone());
    turn(
        &h,
        &s,
        vec![
            step(move |_| call("x", PROPOSAL_TOOL, cancel_args(&from, 1))),
            event("m", "发布会直播提醒", "google"),
        ],
        quiet(),
    );
    assert_eq!(status(&h, &named), ApprovalStatus::Invalidated);
    let google = pending(&h).into_iter().filter(|a| a.kind == "create_google_event").count();
    assert_eq!((google, pending(&h).len()), (2, 3));
}

/// A second proposal never implicitly revises the first, including when
/// proposal control is absent from the environment.
#[test]
fn matching_titles_and_times_do_not_merge_calendars() {
    for setting in [None, Some("off"), Some("1")] {
        let _g = protocol(false);
        match setting {
            Some(value) => std::env::set_var(PROPOSAL_CONTROL_ENV, value),
            None => std::env::remove_var(PROPOSAL_CONTROL_ENV),
        }
        assert_eq!(hatch_tools::control::proposal_control_enabled(), setting == Some("1"));
        let (h, _) = harness();
        let s = session(&h);
        let event = |id: &'static str, calendar: &'static str| {
            step(move |_| {
                call(id, "propose_event", json!({"title": "发布会", "start": "2027-01-05 09:00", "calendar": calendar}))
            })
        };
        let r = turn(
            &h,
            &s,
            vec![event("a", "local"), event("b", "google")],
            quiet(),
        );
        let local = first_id(&result(&h, &s, "a"));
        let google = first_id(&result(&h, &s, "b"));
        assert_ne!(local, google);
        assert_eq!(status(&h, &local), ApprovalStatus::Pending);
        assert_eq!(status(&h, &google), ApprovalStatus::Pending);
        assert_eq!(r.approvals, vec![local, google], "protocol={setting:?}");
    }
}

/// A revision proposes as much as a first call does, so the date it names
/// is checked the same way: returned once, the decision left to the model.
#[test]
fn a_revision_to_a_date_the_user_did_not_name_is_returned_once() {
    let _g = protocol(true);
    // Saturday in Shanghai: "明天" is 2026-12-20.
    let saturday = parse_rfc3339("2026-12-19T10:00:00+08:00").unwrap();
    let wrong = "2032-12-20 15:00";
    for bridged in [false, true] {
        for (second, expected) in [
            ("2026-12-20 16:00", "2026-12-20T16:00:00+08:00"), // corrected
            (wrong, "2032-12-20T15:00:00+08:00"),             // repeated unchanged
        ] {
            let case = format!("bridged={bridged} second={second}");
            let (h, _) = harness();
            let s = session(&h);
            let event = |start: &str| json!({"title": "评审会", "start": start, "calendar": "local"});
            let revise = move |id: &'static str, start: &'static str| {
                step(move |seen| {
                    let args = revise_args(&first_id(&seen[0]), 1, "propose_event", event(start));
                    made(id, bridged, PROPOSAL_TOOL, args)
                })
            };
            let run = |steps: Vec<Step>| {
                let config = AgentConfig { date_check: true, ..quiet() };
                turn_at(&h, &s, "明天下午 3 点开评审会，放到日历上。", &saturday, steps, config)
            };
            let r = run(vec![
                step(move |_| call("a", "propose_event", event("2026-12-20 15:00"))),
                revise("r1", wrong),
                // Seen between the two: nothing has changed yet.
                step(|seen| call("v", PROPOSAL_TOOL, json!({"action": "view", "approval_id": first_id(&seen[0])}))),
                revise("r2", second),
            ]);
            let refusal = result(&h, &s, "r1");
            assert!(refusal.starts_with("ERROR: [date_check]"), "{case}: {refusal}");
            // It is the revision that is to be made again, not a new proposal.
            assert!(refusal.contains(&format!("call {PROPOSAL_TOOL} again")), "{case}: {refusal}");
            let seen: Value = serde_json::from_str(&result(&h, &s, "v")).unwrap();
            assert_eq!((&seen["status"], &seen["version"]), (&json!("pending"), &json!(1)), "{case}");

            let open = pending(&h);
            assert_eq!(open.len(), 1, "{case}: {}", result(&h, &s, "r2"));
            let starts = parse_rfc3339(open[0].payload["starts_at"].as_str().unwrap()).unwrap();
            assert_eq!(starts, parse_rfc3339(expected).unwrap(), "{case}");
            assert_eq!(r.approvals, vec![open[0].id.clone()], "{case}");
        }
    }
}

/// A repeated revision answers with the version it made before. Withdrawn
/// since, that version is not one the user is asked to confirm.
#[test]
fn a_repeated_revision_does_not_report_a_version_withdrawn_since() {
    let _g = protocol(true);
    for bridged in [false, true] {
        let (h, done) = harness();
        let s = session(&h);
        let revise = move |id: &'static str| {
            step(move |seen| {
                let args = revise_args(&first_id(&seen[0]), 1, RESERVE, json!({"qty": 150}));
                made(id, bridged, PROPOSAL_TOOL, args)
            })
        };
        let r = turn(
            &h,
            &s,
            vec![
                reserve("a", 200),
                revise("r1"),
                step(move |seen| {
                    // The reply names the old version first, then the new one.
                    let old = first_id(&seen[0]);
                    let new = first_id(&seen[1].replace(&old, ""));
                    made("c", bridged, PROPOSAL_TOOL, cancel_args(&new, 2))
                }),
                revise("r2"),
            ],
            quiet(),
        );
        let replay = result(&h, &s, "r2");
        assert!(replay.contains("invalidated"), "bridged={bridged}: {replay}");
        assert!(pending(&h).is_empty(), "bridged={bridged}: {}", result(&h, &s, "c"));
        assert!(r.approvals.is_empty(), "bridged={bridged}: {:?}", r.approvals);
        assert!(done.lock().unwrap().is_empty(), "bridged={bridged}");
    }
}

/// The user can decide from another window while the model is working. A
/// decided version is no longer waiting, but it stays part of the task: what
/// was decided, and what ran, is still there to be checked.
#[test]
fn a_repeated_revision_does_not_report_a_version_decided_since() {
    let _g = protocol(true);
    for bridged in [false, true] {
        for (approve, run, recorded) in [
            (false, false, "状态 rejected"),
            (true, false, "已批准，等待执行"),
            (true, true, "已批准并执行"),
        ] {
            let case = format!("bridged={bridged} approve={approve} run={run}");
            let (mut h, done) = harness();
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("shared.db");
            h.db = hatch_store::Db::open(&path).unwrap();
            let s = session(&h);
            let revise = move |id: &'static str, old: &str| {
                made(id, bridged, PROPOSAL_TOOL, revise_args(old, 1, RESERVE, json!({"qty": 150})))
            };
            let ran = done.clone();
            let r = turn(
                &h,
                &s,
                vec![
                    reserve("a", 200),
                    step(move |seen| revise("r1", &first_id(&seen[0]))),
                    step(move |seen| {
                        let old = first_id(&seen[0]);
                        let new = first_id(&seen[1].replace(&old, ""));
                        let (db, t) = (hatch_store::Db::open(&path).unwrap(), now());
                        ApprovalQueue::new(&db).decide(&new, approve, "elsewhere", &t).unwrap();
                        if run {
                            let exec = ExecutorRegistry::new().with(Arc::new(Recording(ran.clone())));
                            execute_approved(&db, &exec, &new, &t).unwrap();
                        }
                        revise("r2", &old)
                    }),
                ],
                AgentConfig { completeness_check: true, ..Default::default() },
            );
            assert_eq!(r.stop, StopReason::Answered, "{case}");
            assert!(pending(&h).is_empty(), "{case}");
            assert!(r.approvals.is_empty(), "{case}: {:?} {}", r.approvals, result(&h, &s, "r2"));
            assert_eq!(done.lock().unwrap().len(), usize::from(run), "{case}: never run again");

            let old = first_id(&result(&h, &s, "a"));
            let new = first_id(&result(&h, &s, "r1").replace(&old, ""));
            let checked = SessionStore::new(&h.db)
                .transcript(&s)
                .unwrap()
                .into_iter()
                .any(|m| m.content.contains(&format!("审批 {new}")) && m.content.contains(recorded));
            assert!(checked, "{case}: the self-check lost the decided version");
        }
    }
}

#[test]
fn revising_an_event_leaves_other_times_and_other_actions_pending() {
    let _g = protocol(true);
    let (h, _) = harness();
    let s = session(&h);
    let event = |start: &str| json!({"title": "评审", "start": start});
    let r = turn(
        &h,
        &s,
        vec![
            step(move |_| call("first", "propose_event", event("2027-01-05 09:00"))),
            step(move |_| call("later", "propose_event", event("2027-01-12 09:00"))),
            step(|_| {
                call(
                    "mail",
                    "propose_email",
                    json!({"to": ["sam@corp.example"], "subject": "评审", "body": "评审时间待定。"}),
                )
            }),
            step(move |seen| {
                let args = revise_args(&first_id(&seen[0]), 1, "propose_event", event("2027-01-05 10:00"));
                call("change", PROPOSAL_TOOL, args)
            }),
        ],
        quiet(),
    );
    let first = first_id(&result(&h, &s, "first"));
    let new = ApprovalQueue::new(&h.db).successor_of(&first).unwrap().unwrap();
    assert_eq!(status(&h, &first), ApprovalStatus::Invalidated);
    let later = first_id(&result(&h, &s, "later"));
    let mail = first_id(&result(&h, &s, "mail"));
    for id in [&later, &mail, &new] {
        assert_eq!(status(&h, id), ApprovalStatus::Pending);
    }
    assert_eq!(r.approvals, vec![later, mail, new]);
}
