//! Viewing and cancelling a proposal (T09), end to end through the agent
//! loop: made directly or through the bridge, on its own or under a plan
//! step. The tool is a stand-in with no mail or calendar meaning: an
//! inventory reservation through a connector.
//!
//! A cancelled reservation never runs and is not quietly proposed again;
//! the separate one beside it stays; the plan it came from stays approved
//! with the step undone; and what already ran, or may have, cannot be
//! cancelled away.

use hatch_agent::{Agent, AgentConfig, SessionStore, TurnReport};
use hatch_core::time::now;
use hatch_core::{CancelToken, Error, Result};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Router, ToolCall};
use hatch_plan::{
    pending_plan_approval, replan_local, PlanApproveExecutor, PlanStep, PlanStore, ReplanStep,
    RiskLevel, StepStatus,
};
use hatch_policy::{
    ActionClass, Approval, ApprovalQueue, ApprovalStatus, CancelRefusal, Cancelled, GrantStore,
    NewGrant, Revised, StepClaims,
};
use hatch_test_support::agent::{call, Harness};
use hatch_office::office_registry;
use hatch_tools::operation::SEPARATE_FROM_ARG;
use hatch_tools::{
    cancel_pending, dispatch_call, execute_approved, revise_pending, view_proposal, ActionExecutor,
    ConnectorTool, ExecContext, ExecOutcome, ExecutorRegistry, RevisionCall, ToolContext,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

// The verification mode and the separate-operation switch are read from
// the environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

const RESERVE: &str = "connector_stock_reserve";

/// Records every reservation carried out, then ends as `ending` says.
struct Recording {
    done: Arc<Mutex<Vec<Value>>>,
    ending: fn() -> Result<String>,
}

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
        self.done.lock().unwrap().push(payload["arguments"].clone());
        (self.ending)()
    }
}

fn harness_ending(ending: fn() -> Result<String>) -> (Harness, Arc<Mutex<Vec<Value>>>) {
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
        .with(Arc::new(Recording { done: done.clone(), ending }));
    (h, done)
}

fn harness() -> (Harness, Arc<Mutex<Vec<Value>>>) {
    harness_ending(|| Ok("reserved".into()))
}

fn unbound() -> AgentConfig {
    AgentConfig {
        completeness_check: false,
        ..Default::default()
    }
}

/// One turn of scripted calls in `session`, then an answer.
fn turn(h: &Harness, session: &str, calls: Vec<ToolCall>, config: AgentConfig) -> TurnReport {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    std::env::set_var(hatch_tools::operation::SEPARATE_OPERATIONS_ENV, "1");
    let script = vec![
        ChatResponse::calls(calls),
        ChatResponse::text("好了。"),
        ChatResponse::text("好了。"),
    ];
    let router = Router::single(Arc::new(ScriptedModel::ok("m", script)));
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config,
    };
    agent.run_turn(session, "从 A 仓库预留 200 件。", &now()).unwrap()
}

fn session(h: &Harness) -> String {
    SessionStore::new(&h.db).create("t", &now()).unwrap()
}

/// A reservation call, made directly or through the bridge.
fn reserve(id: &str, bridged: bool, args: Value) -> ToolCall {
    if bridged {
        call(id, "use_tool", json!({"name": RESERVE, "arguments": args}))
    } else {
        call(id, RESERVE, args)
    }
}

/// The one approval a turn of `calls` queued.
fn proposed(h: &Harness, session: &str, calls: Vec<ToolCall>, config: AgentConfig) -> String {
    let r = turn(h, session, calls, config);
    assert_eq!(r.approvals.len(), 1, "{:?}", r.approvals);
    r.approvals[0].clone()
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

fn reservations(h: &Harness) -> Vec<Approval> {
    ApprovalQueue::new(&h.db)
        .list(None)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == "connector_call")
        .collect()
}

#[test]
fn a_cancelled_reservation_never_runs_and_leaves_the_separate_one() {
    for bridged in [false, true] {
        let case = format!("bridged={bridged}");
        let (h, done) = harness();
        let s = session(&h);
        let a = proposed(&h, &s, vec![reserve("a", bridged, json!({"qty": 200}))], unbound());
        let b = proposed(
            &h,
            &s,
            vec![reserve("b", bridged, json!({"qty": 200, SEPARATE_FROM_ARG: a}))],
            unbound(),
        );
        let ctx = scope_of(&h, &a);

        // Revised, then the revised version is withdrawn from a later turn.
        let arguments = json!({"qty": 150});
        let revised = revise_pending(
            &h.tools,
            &h.exec,
            &h.gate,
            &ctx,
            &RevisionCall {
                approval_id: &a,
                expected_version: 1,
                request_id: "r1",
                tool: RESERVE,
                arguments: &arguments,
            },
        )
        .unwrap();
        let Revised::Created { id: a2, .. } = revised else {
            panic!("{case}: {revised:?}");
        };
        let mut later = scope_of(&h, &a2);
        later.turn_id = "later-turn".into();
        let v = view_proposal(&later, &a).unwrap().unwrap();
        assert_eq!((v.version, v.latest_id.as_str()), (1, a2.as_str()), "{case}");
        // The version the caller names is the one it withdraws, or none.
        assert_eq!(
            cancel_pending(&later, &a, 1).unwrap(),
            Cancelled::Refused(CancelRefusal::Stale { latest: 2 }),
            "{case}"
        );
        assert_eq!(cancel_pending(&later, &a2, 2).unwrap(), Cancelled::Done, "{case}");
        assert_eq!(cancel_pending(&later, &a2, 2).unwrap(), Cancelled::Already, "{case}");

        let q = ApprovalQueue::new(&h.db);
        let t = now();
        for id in [&a, &a2] {
            assert!(q.decide(id, true, "late", &t).is_err(), "{case}");
            assert!(execute_approved(&h.db, &h.exec, id, &t).is_err(), "{case}");
        }
        assert!(done.lock().unwrap().is_empty(), "{case}");
        // B is still its own operation, decided on its own.
        assert_eq!(q.get(&b).unwrap().status, ApprovalStatus::Pending, "{case}");
        q.decide(&b, true, "ok", &t).unwrap();
        let ran = execute_approved(&h.db, &h.exec, &b, &t).unwrap();
        assert!(matches!(ran, ExecOutcome::Executed(_)), "{case}: {ran:?}");
        assert_eq!(*done.lock().unwrap(), vec![json!({"qty": 200})], "{case}");
    }
}

#[test]
fn another_conversation_neither_sees_nor_cancels_it() {
    let (h, _) = harness();
    let s = session(&h);
    let a = proposed(&h, &s, vec![reserve("a", false, json!({"qty": 200}))], unbound());
    let mut stranger = scope_of(&h, &a);
    stranger.origin = "chat:someone-else".into();
    assert!(view_proposal(&stranger, &a).unwrap().is_none());
    for id in [a.as_str(), "apr_forged"] {
        assert_eq!(cancel_pending(&stranger, id, 1).unwrap(), Cancelled::Refused(CancelRefusal::Unknown));
    }
    assert_eq!(ApprovalQueue::new(&h.db).get(&a).unwrap().status, ApprovalStatus::Pending);
}

#[test]
fn the_same_call_after_a_cancellation_neither_asks_again_nor_runs() {
    let (h, done) = harness();
    let s = session(&h);
    let a = proposed(&h, &s, vec![reserve("a", false, json!({"qty": 200}))], unbound());
    let ctx = scope_of(&h, &a);
    assert_eq!(cancel_pending(&ctx, &a, 1).unwrap(), Cancelled::Done);
    // Consent given since then covers such actions in general. It must not
    // turn a retry of the withdrawn call into the action itself.
    GrantStore::new(&h.db)
        .add(
            &NewGrant {
                class: ActionClass::ExecCommand,
                recipients: vec!["*".into()],
                max_uses: None,
                allow_when_tainted: true,
                expires_at: None,
                note: String::new(),
            },
            &now(),
        )
        .unwrap();
    for turn_id in [ctx.turn_id.clone(), "later-turn".to_string()] {
        let mut again = scope_of(&h, &a);
        again.turn_id = turn_id.clone();
        dispatch_call(&h.tools, &h.exec, &h.gate, &call("a", RESERVE, json!({"qty": 200})), &again);
        assert_eq!(reservations(&h).len(), 1, "{turn_id}");
        assert_eq!(ApprovalQueue::new(&h.db).get(&a).unwrap().status, ApprovalStatus::Invalidated, "{turn_id}");
    }
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn cancelling_a_plan_steps_proposal_leaves_the_plan_and_the_step_undone() {
    for bridged in [false, true] {
        let case = format!("bridged={bridged}");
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
        let q = ApprovalQueue::new(&h.db);
        let entry = pending_plan_approval(&h.db, &plan.id).unwrap().unwrap();
        q.decide(&entry.id, true, "ok", &t).unwrap();
        execute_approved(&h.db, &h.exec, &entry.id, &t).unwrap();
        let config = AgentConfig { plan_id: Some(plan.id.clone()), ..unbound() };
        let s = session(&h);
        let held = proposed(&h, &s, vec![reserve("one", bridged, json!({"qty": 200}))], config.clone());

        let scope = hatch_policy::plan_scope(&plan.id);
        let claims = StepClaims::new(&h.db);
        assert_eq!(claims.progress(&scope, 1).unwrap().len(), 1, "{case}");
        let before = store.get(&plan.id).unwrap().unwrap();
        assert_eq!(cancel_pending(&scope_of(&h, &held), &held, 1).unwrap(), Cancelled::Done, "{case}");
        // The step did not run: nothing holds it, and nothing says it is done.
        assert!(claims.progress(&scope, 1).unwrap().is_empty(), "{case}");
        let after = store.get(&plan.id).unwrap().unwrap();
        assert_eq!((after.status, after.version), (before.status, before.version), "{case}");

        // The step's call again is not quietly proposed anew.
        turn(&h, &s, vec![reserve("two", bridged, json!({"qty": 200}))], config);
        assert_eq!(reservations(&h).len(), 1, "{case}");

        // Replanning keeps the cancellation as it was recorded.
        let record = q.cancellation_of(&held).unwrap();
        assert!(record.is_some(), "{case}");
        let note = q.get(&held).unwrap().note;
        replan_local(
            &h.db,
            &plan.id,
            1,
            &[ReplanStep { step_id: "s1".into(), edit: None }],
            "edit plan",
            &now(),
        )
        .unwrap();
        assert_eq!(q.get(&held).unwrap().note, note, "{case}");
        assert_eq!(q.cancellation_of(&held).unwrap(), record, "{case}");
        assert!(done.lock().unwrap().is_empty(), "{case}");
    }
}

#[test]
fn what_ran_or_may_have_run_cannot_be_cancelled_or_revised_away() {
    // (how the executor ends, what the view says the action did)
    type Ending = (&'static str, fn() -> Result<String>, &'static str);
    let endings: [Ending; 5] = [
        ("success", || Ok("reserved".into()), "applied"),
        ("reported error", || Ok(r#"{"isError": true, "text": "3 of 5 lines reserved"}"#.into()), "uncertain"),
        ("executor error", || Err(Error::Invalid("stopped half way".into())), "uncertain"),
        ("lost receipt", || Err(Error::UnknownOutcome("connection lost".into())), "uncertain"),
        ("definite refusal", || Err(Error::not_attempted("refused before sending")), "not_run"),
    ];
    for (name, ending, outcome) in endings {
        let (h, done) = harness_ending(ending);
        let s = session(&h);
        let a = proposed(&h, &s, vec![reserve("a", false, json!({"qty": 200}))], unbound());
        let q = ApprovalQueue::new(&h.db);
        let t = now();
        q.decide(&a, true, "ok", &t).unwrap();
        execute_approved(&h.db, &h.exec, &a, &t).unwrap();
        let before = q.get(&a).unwrap();
        let ctx = scope_of(&h, &a);

        let cancelled = cancel_pending(&ctx, &a, 1).unwrap();
        assert!(matches!(cancelled, Cancelled::Refused(_)), "{name}: {cancelled:?}");
        let arguments = json!({"qty": 150});
        let revised = revise_pending(
            &h.tools,
            &h.exec,
            &h.gate,
            &ctx,
            &RevisionCall {
                approval_id: &a,
                expected_version: 1,
                request_id: "r1",
                tool: RESERVE,
                arguments: &arguments,
            },
        )
        .unwrap();
        assert!(matches!(revised, Revised::Refused(_)), "{name}: {revised:?}");
        let after = q.get(&a).unwrap();
        assert_eq!((after.status, after.note), (before.status, before.note), "{name}");
        let v = view_proposal(&ctx, &a).unwrap().unwrap();
        assert_eq!((v.outcome, v.cancelled), (outcome, None), "{name}");
        assert_eq!(reservations(&h).len(), 1, "{name}");
        assert_eq!(done.lock().unwrap().len(), 1, "{name}: never attempted twice");
    }
}
