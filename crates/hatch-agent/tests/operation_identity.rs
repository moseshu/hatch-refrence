//! Which logical operation a write belongs to, and which plan step a write
//! carried out (twelfth audit P0-2, P0-3). The tools are stand-ins with no
//! mail or calendar meaning: a team-board cell and an inventory
//! reservation through a connector, reached directly or through the
//! bridge.
//!
//! * One write finishes one plan step: the step its execution claimed,
//!   never also a step whose empty arguments it fits, whatever the step
//!   order and however the tool was reached.
//! * In one conversation, a plan step and a standalone proposal of the same
//!   action are never one approval, in either order. The later call is
//!   neither given the earlier approval nor queued again: the model is told
//!   which approval holds the action. Once it names that approval to
//!   declare a separate operation, each has its own, and replanning voids
//!   only the plan's.

use hatch_agent::{Agent, AgentConfig, SessionStore, TurnReport};
use hatch_core::time::now;
use hatch_core::{Error, Result};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Router, ToolCall, ToolSpec};
use hatch_plan::{
    pending_plan_approval, replan_local, PlanApproveExecutor, PlanStep, PlanStore, ReplanStep,
    RiskLevel, StepStatus,
};
use hatch_policy::{ActionClass, ApprovalQueue, ApprovalStatus, ClaimStatus, NewApproval};
use hatch_test_support::agent::{call, Harness};
use hatch_office::office_registry;
use hatch_tools::operation::SEPARATE_FROM_ARG;
use hatch_tools::{
    execute_approved, ActionExecutor, ConnectorTool, ExecContext, ExecOutcome, ExecutorRegistry,
    PlannedAction, Tool, ToolContext, ToolOutput,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// The verification mode and the separate-operation switch are read from
// the environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Sets one cell of a team board, through an approval its class lets run
/// at once.
struct Board;

impl Tool for Board {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "board_set".into(),
            description: "Set one cell of the team board.".into(),
            parameters: json!({"type": "object", "properties": {"cell": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::WriteFile
    }
    fn plan(&self, _args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        Ok(PlannedAction {
            class: Some(ActionClass::WriteFile),
            summary: "board".into(),
            ..Default::default()
        })
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid("runs via approval".into()))
    }
    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        Ok(Some(NewApproval {
            idempotency_key: format!("board:{}:{}", ctx.origin, args),
            kind: "board_set".into(),
            class: ActionClass::WriteFile,
            title: "set a board cell".into(),
            preview: args.to_string(),
            payload: args.clone(),
            reasons: vec![],
            origin: ctx.origin.clone(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        }))
    }
}

/// Counts what each executor carried out.
struct Counting(&'static str, Arc<AtomicUsize>);

impl ActionExecutor for Counting {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&[self.0], payload.clone())
    }

    fn kind(&self) -> &'static str {
        self.0
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok("done".into())
    }
}

fn step(id: &str, tool: &str, args: Value) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: format!("step {id}"),
        tool: tool.into(),
        arguments: args,
        files: vec![],
        expected: format!("step {id} done"),
        risk: RiskLevel::Low,
        status: StepStatus::Pending,
        output: String::new(),
        approval_id: None,
    }
}

const RESERVE: &str = "connector_stock_reserve";

/// A harness with the board and the inventory connector, a config bound to
/// an approved plan of `steps`, and the counts of board writes and
/// reservations carried out.
fn planned(steps: Vec<PlanStep>) -> (Harness, AgentConfig, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let mut h = Harness::new();
    h.tools = office_registry().with(Arc::new(Board)).with(Arc::new(ConnectorTool {
        connector: "stock".into(),
        op: "reserve".into(),
        description: "Reserve units of stock".into(),
        parameters: json!({"type": "object", "properties": {"qty": {"type": "integer"}}}),
        read_only: false,
    }));
    let (board, stock) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    h.exec = ExecutorRegistry::new()
        .with(Arc::new(PlanApproveExecutor::new("test")))
        .with(Arc::new(Counting("board_set", board.clone())))
        .with(Arc::new(Counting("connector_call", stock.clone())));
    let t = now();
    let plan = PlanStore::new(&h.db)
        .create("整理库存", "库存就绪", "m", steps, false, &t)
        .unwrap();
    let entry = pending_plan_approval(&h.db, &plan.id).unwrap().unwrap();
    ApprovalQueue::new(&h.db).decide(&entry.id, true, "ok", &t).unwrap();
    let out = execute_approved(&h.db, &h.exec, &entry.id, &t).unwrap();
    assert!(matches!(out, ExecOutcome::Executed(_)), "{out:?}");
    let config = AgentConfig {
        plan_id: Some(plan.id),
        ..unbound()
    };
    (h, config, board, stock)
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
    // These tests exercise the separate-operation protocol, which is off
    // unless switched on.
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
    agent.run_turn(session, "预订 200 件库存。", &now()).unwrap()
}

fn session(h: &Harness) -> String {
    SessionStore::new(&h.db).create("t", &now()).unwrap()
}

#[test]
fn one_write_finishes_only_the_step_its_claim_names() {
    for reverse in [false, true] {
        for bridged in [false, true] {
            let mut steps = vec![
                step("empty", "board_set", json!({})),
                step("exact", "board_set", json!({"cell": "A1"})),
            ];
            if reverse {
                steps.reverse();
            }
            let (h, config, board, _) = planned(steps);
            let one = if bridged {
                call("one", "use_tool", json!({"name": "board_set", "arguments": {"cell": "A1"}}))
            } else {
                call("one", "board_set", json!({"cell": "A1"}))
            };
            let s = session(&h);
            let r = turn(&h, &s, vec![one], config.clone());
            let case = format!("reverse={reverse} bridged={bridged}");
            assert_eq!(board.load(Ordering::SeqCst), 1, "{case}");
            let scope = hatch_policy::plan_scope(config.plan_id.as_deref().unwrap());
            let claims: Vec<_> = hatch_policy::StepClaims::new(&h.db)
                .progress(&scope, 1)
                .unwrap()
                .into_iter()
                .map(|c| (c.step_id, c.status))
                .collect();
            assert_eq!(claims, vec![("exact".to_string(), ClaimStatus::Done)], "{case}");
            let p = r.plan.expect("bound turn reports coverage");
            assert_eq!(p.covered, vec!["exact"], "{case}: {p:?}");
            assert_eq!(p.uncovered, vec!["empty"], "{case}: {p:?}");
        }
    }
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

#[test]
fn a_plan_step_and_a_standalone_reservation_are_never_one_approval() {
    for plan_first in [true, false] {
        let case = format!("plan_first={plan_first}");
        let (h, plan, _, stock) = planned(vec![step("s1", RESERVE, json!({"qty": 200}))]);
        let plan_id = plan.plan_id.clone().unwrap();
        let (first_config, later_config) = if plan_first {
            (plan.clone(), unbound())
        } else {
            (unbound(), plan.clone())
        };
        let s = session(&h);
        let first = turn(&h, &s, vec![call("one", RESERVE, json!({"qty": 200}))], first_config);
        assert_eq!(first.approvals.len(), 1, "{case}");
        let held = first.approvals[0].clone();

        // Another turn, another call id, the same action: not the same
        // approval, and no second one either.
        let again = turn(
            &h,
            &s,
            vec![call("two", RESERVE, json!({"qty": 200}))],
            later_config.clone(),
        );
        assert!(again.approvals.is_empty(), "{case}: {:?}", again.approvals);
        let reply = result(&h, &s, "two");
        assert!(reply.starts_with("ERROR: [unclear_operation]"), "{case}: {reply}");
        assert!(reply.contains(&held) && reply.contains(SEPARATE_FROM_ARG), "{case}: {reply}");
        assert_eq!(ApprovalQueue::new(&h.db).list(None).unwrap().iter().filter(|a| a.kind == "connector_call").count(), 1, "{case}");

        // Declared separate, it gets an approval of its own.
        let separate = turn(
            &h,
            &s,
            vec![call("three", RESERVE, json!({"qty": 200, SEPARATE_FROM_ARG: held}))],
            later_config,
        );
        assert_eq!(separate.approvals.len(), 1, "{case}: {}", result(&h, &s, "three"));
        let own = separate.approvals[0].clone();
        assert_ne!(own, held, "{case}");
        let q = ApprovalQueue::new(&h.db);
        assert_eq!(q.get(&own).unwrap().payload["arguments"], json!({"qty": 200}), "{case}");

        // Replanning voids the plan step's approval, never the other one.
        let (planned_id, standalone) = if plan_first { (held, own) } else { (own, held) };
        replan_local(
            &h.db,
            &plan_id,
            1,
            &[ReplanStep {
                step_id: "s1".into(),
                edit: None,
            }],
            "edit plan",
            &now(),
        )
        .unwrap();
        assert_eq!(q.get(&planned_id).unwrap().status, ApprovalStatus::Invalidated, "{case}");
        assert_eq!(q.get(&standalone).unwrap().status, ApprovalStatus::Pending, "{case}");
        assert_eq!(stock.load(Ordering::SeqCst), 0, "{case}");
    }
}
