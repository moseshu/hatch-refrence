//! D2 end to end: a turn bound to a plan re-anchors every N steps and
//! stops on drift; unbound turns and inactive plans behave as before.

use hatch_test_support::agent as common;

use hatch_agent::{
    Agent, AgentConfig, ChildRegistry, RegistryEntry, RunStatus, RunStore, SessionStore, StopReason,
};
use hatch_core::time::{now, Timestamp};
use hatch_core::CancelToken;
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Role, Router, ToolCall};
use hatch_plan::{
    pending_plan_approval, Plan, PlanApproveExecutor, PlanStatus, PlanStep, PlanStore, RiskLevel,
    StepStatus,
};
use hatch_policy::{ApprovalQueue, Gatekeeper, PolicyConfig};
use hatch_store::Db;
use hatch_office::office_registry;
use hatch_tools::{execute_approved, ExecOutcome, ExecutorRegistry};
use serde_json::json;
use std::sync::Arc;

fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
    }
}

fn step(id: &str, title: &str, tool: &str, args: serde_json::Value) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: title.into(),
        tool: tool.into(),
        arguments: args,
        files: vec![],
        expected: format!("{title}完成"),
        risk: RiskLevel::Low,
        status: StepStatus::Pending,
        output: String::new(),
        approval_id: None,
    }
}

fn steps() -> Vec<PlanStep> {
    vec![
        step("s1", "查记忆 x", "memory_search", json!({"query": "x"})),
        step("s2", "查记忆 y", "memory_search", json!({"query": "y"})),
    ]
}

/// Create a plan and approve it through the queue, the way
/// `hatch plan approve` does.
fn approved_plan(db: &Db, exec: &ExecutorRegistry, now: &Timestamp) -> Plan {
    let plan = PlanStore::new(db)
        .create("整理资料", "资料齐整", "m", steps(), false, now)
        .unwrap();
    let entry = pending_plan_approval(db, &plan.id).unwrap().unwrap();
    ApprovalQueue::new(db)
        .decide(&entry.id, true, "ok", now)
        .unwrap();
    let out = execute_approved(db, exec, &entry.id, now).unwrap();
    assert!(
        matches!(out, ExecOutcome::Executed(_)),
        "expected Executed, got {out:?}"
    );
    PlanStore::new(db).get(&plan.id).unwrap().unwrap()
}

fn env() -> (Db, ExecutorRegistry) {
    let db = Db::open_in_memory().unwrap();
    let exec = ExecutorRegistry::new().with(Arc::new(PlanApproveExecutor::new("test")));
    (db, exec)
}

fn agent<'a>(
    db: &'a Db,
    router: &'a Router,
    exec: &'a ExecutorRegistry,
    gate: &'a Gatekeeper,
    tools: &'a hatch_tools::Registry,
    plan_id: Option<String>,
) -> Agent<'a> {
    Agent {
        db,
        router,
        tools,
        executors: exec,
        gate,
        config: AgentConfig {
            plan_id,
            ..Default::default()
        },
    }
}

#[test]
fn bound_turn_hides_and_refuses_delegation_but_can_pause_and_cancel() {
    for running in [false, true] {
        let (db, exec) = env();
        let db = Arc::new(db);
        let now = now();
        let plan = approved_plan(&db, &exec, &now);
        if running {
            PlanStore::new(&db)
                .set_running(&plan.id, true, &now)
                .unwrap();
        }
        let gate = Gatekeeper::new(PolicyConfig::default());
        let tools = office_registry();
        let registry = Arc::new(ChildRegistry::new(db.clone()));
        let session = SessionStore::new(&db).create("t", &now).unwrap();
        let parent = format!("session:{session}");
        let store = RunStore::new(&db);
        let (_sleeper, pid) = common::LiveSleeper::spawn();
        for id in ["sa_pause", "sa_cancel"] {
            store
                .create(
                    id,
                    &parent,
                    &session,
                    1,
                    "explore",
                    "查预算",
                    RunStatus::Running,
                    &now,
                )
                .unwrap();
        }
        store.set_child_pid("sa_pause", pid).unwrap();
        let (entry, mut steer_rx) =
            RegistryEntry::new(CancelToken::new(), session.clone(), parent.clone());
        assert!(registry.register("sa_pause", entry));
        let cancel = CancelToken::new();
        let (entry, _rx) = RegistryEntry::new(cancel.clone(), session.clone(), parent);
        assert!(registry.register("sa_cancel", entry));

        let task = json!({"task": "查资料", "type": "explore"});
        let model = Arc::new(ScriptedModel::ok(
            "m",
            vec![
                ChatResponse::calls(vec![
                    call("delegate", "delegate", task.clone()),
                    call("parallel", "delegate_parallel", json!({"tasks": [task]})),
                    call(
                        "steer",
                        "steer_subagent",
                        json!({"run_id": "sa_pause", "message": "改查报价"}),
                    ),
                    call("pause", "pause_subagent", json!({"run_id": "sa_pause"})),
                    call("cancel", "cancel_subagent", json!({"run_id": "sa_cancel"})),
                    call("search", "memory_search", json!({"query": "x"})),
                ]),
                ChatResponse::calls(vec![call(
                    "resume",
                    "resume_subagent",
                    json!({"run_id": "sa_pause"}),
                )]),
                ChatResponse::text("查完了"),
            ],
        ));
        let router = Router::single(model.clone());
        let mut a = agent(&db, &router, &exec, &gate, &tools, Some(plan.id));
        a.config.delegation = common::async_config(registry).delegation;

        let report = a.run_turn(&session, "按计划整理", &now).unwrap();
        assert_eq!(report.stop, StopReason::Answered);
        let coverage = report.plan.as_ref().unwrap();
        assert_eq!(coverage.covered, ["s1"]);
        assert_eq!(coverage.off_plan, ["pause_subagent"]);
        assert!(coverage.drift.is_none());

        let requests = model.requests();
        assert_eq!(requests.len(), 3);
        let restricted = [
            "delegate",
            "delegate_parallel",
            "resume_subagent",
            "steer_subagent",
        ];
        for req in &requests {
            assert!(req
                .tools
                .iter()
                .all(|tool| !restricted.contains(&tool.name.as_str())));
            for name in ["pause_subagent", "cancel_subagent", "memory_search"] {
                assert!(req.tools.iter().any(|tool| tool.name == name), "{name}");
            }
        }
        let results: Vec<_> = requests[2]
            .messages
            .iter()
            .filter(|message| message.role == Role::Tool)
            .map(|message| message.text_content())
            .collect();
        for name in restricted {
            let refusal =
                format!("ERROR: {name} is unavailable while this turn is bound to a plan.");
            assert!(results.contains(&refusal), "{results:?}");
        }
        assert_eq!(
            store.list(Some(&session), 10).unwrap().len(),
            2,
            "{report:?}"
        );
        assert_eq!(
            store.get("sa_pause").unwrap().unwrap().status,
            RunStatus::Paused
        );
        assert!(matches!(
            steer_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert!(cancel.is_cancelled());
    }
}

#[test]
fn only_a_turn_that_names_no_plan_allows_delegation() {
    let (db, exec) = env();
    let now = now();
    let draft = PlanStore::new(&db)
        .create("草稿任务", "", "m", steps(), true, &now)
        .unwrap();
    assert_eq!(draft.status, PlanStatus::Draft);
    let gate = Gatekeeper::new(PolicyConfig::default());
    let tools = office_registry();

    for plan_id in [None, Some("plan_missing".into()), Some(draft.id)] {
        let (router, seen) = common::model(|req| {
            if req.messages[0]
                .text_content()
                .contains("Your role: sub-agent")
            {
                ChatResponse::text("子代理已完成")
            } else if req
                .messages
                .iter()
                .any(|message| message.role == Role::Tool)
            {
                ChatResponse::text("查完了")
            } else {
                ChatResponse::calls(vec![call(
                    "delegate",
                    "delegate",
                    json!({"task": "查资料", "type": "explore"}),
                )])
            }
        });
        let named = plan_id.is_some();
        let mut a = agent(&db, &router, &exec, &gate, &tools, plan_id);
        let mut delegation =
            hatch_agent::Delegation::root(Arc::new(hatch_agent::TypeRegistry::builtin()));
        delegation.spawn = hatch_agent::SpawnMode::InProcess;
        a.config.delegation = Some(delegation);
        let session = SessionStore::new(&db).create("t", &now).unwrap();

        let report = a.run_turn(&session, "查资料", &now).unwrap();
        assert_eq!(report.stop, StopReason::Answered);
        assert!(report.plan.is_none());
        let offered = seen.lock().unwrap()[0]
            .tools
            .iter()
            .any(|tool| tool.name == "delegate");
        let runs = RunStore::new(&db).list(Some(&session), 10).unwrap();
        if named {
            // A named plan that cannot bind (missing, draft) is not "no
            // plan": work that could run outside the turn's trace stays
            // unavailable, as under a bound plan.
            assert!(!offered);
            assert!(runs.is_empty(), "{report:?}");
        } else {
            assert!(offered);
            assert_eq!(runs.len(), 1, "{report:?}");
            assert_eq!(runs[0].status, RunStatus::Completed);
        }
    }
}

#[test]
fn anchor_appears_on_anchor_steps_only() {
    let (db, exec) = env();
    let now = now();
    let plan = approved_plan(&db, &exec, &now);
    assert_eq!(plan.status, PlanStatus::Approved);
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "memory_search", json!({"query": "x"}))]),
            ChatResponse::calls(vec![call("2", "memory_search", json!({"query": "y"}))]),
            ChatResponse::text("做完了"),
            // The first finish after two lookups triggers the completeness check.
            ChatResponse::text("做完了"),
        ],
    ));
    let router = Router::single(model.clone());
    let gate = Gatekeeper::new(PolicyConfig::default());
    let tools = office_registry();
    let a = agent(&db, &router, &exec, &gate, &tools, Some(plan.id.clone()));
    let s = SessionStore::new(&db).create("t", &now).unwrap();
    let r = a.run_turn(&s, "按计划整理", &now).unwrap();
    assert_eq!(r.stop, StopReason::Answered);
    // Step 0 (anchor) and step 2 (anchor again, N=2) carry the plan;
    // step 1 does not.
    let sys = |i: usize| model.requests()[i].messages[0].text_content();
    assert!(sys(0).contains("Plan in progress") && sys(0).contains("资料齐整"), "{}", sys(0));
    assert!(sys(0).contains("查记忆 x") && sys(0).contains("查记忆 x完成"), "{}", sys(0));
    assert!(!sys(1).contains("Plan in progress"), "{}", sys(1));
    assert!(sys(2).contains("Plan in progress"), "{}", sys(2));
    let p = r.plan.expect("bound turn reports coverage");
    assert_eq!(p.plan_id, plan.id);
    assert_eq!(p.covered, vec!["s1", "s2"]);
    assert!(p.uncovered.is_empty() && p.off_plan.is_empty() && p.drift.is_none());
    assert_eq!(
        PlanStore::new(&db).get(&plan.id).unwrap().unwrap().status,
        PlanStatus::Approved,
        "an on-plan turn leaves the plan alone"
    );
}

#[test]
fn off_plan_write_stops_and_flags_reapproval() {
    let (db, exec) = env();
    let now = now();
    let plan = approved_plan(&db, &exec, &now);
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "memory_search", json!({"query": "x"}))]),
            ChatResponse::calls(vec![call("2", "memory_add", json!({"text": "私自记的"}))]),
            ChatResponse::text("不该到这里"),
        ],
    ));
    let router = Router::single(model);
    let gate = Gatekeeper::new(PolicyConfig::default());
    let tools = office_registry();
    let a = agent(&db, &router, &exec, &gate, &tools, Some(plan.id.clone()));
    let s = SessionStore::new(&db).create("t", &now).unwrap();
    let r = a.run_turn(&s, "按计划整理", &now).unwrap();
    assert!(
        matches!(&r.stop, StopReason::PlanDeviation(m) if m.contains("mutating call")),
        "got {:?}",
        r.stop
    );
    let p = r.plan.as_ref().expect("drift turn reports coverage");
    assert_eq!(p.covered, vec!["s1"]);
    assert_eq!(p.uncovered, vec!["s2"]);
    assert_eq!(p.off_plan, vec!["memory_add"]);
    assert!(p.drift.as_ref().unwrap().contains("mutating call"));
    assert!(r.receipt().contains("偏离计划") && r.receipt().contains("计划覆盖：1 / 2 步"));
    let after = PlanStore::new(&db).get(&plan.id).unwrap().unwrap();
    assert_eq!(after.status, PlanStatus::NeedsReapproval);
    assert!(pending_plan_approval(&db, &plan.id).unwrap().is_some(), "a fresh approval was submitted");
    let (_, history) = SessionStore::new(&db).active(&s).unwrap();
    assert!(history.last().unwrap().message.text_content().contains("已偏离计划"));
}

#[test]
fn two_consecutive_off_plan_reads_stop() {
    let (db, exec) = env();
    let now = now();
    let plan = approved_plan(&db, &exec, &now);
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "memory_search", json!({"query": "nope"}))]),
            ChatResponse::calls(vec![call("2", "memory_search", json!({"query": "nah"}))]),
            ChatResponse::text("不该到这里"),
        ],
    ));
    let router = Router::single(model);
    let gate = Gatekeeper::new(PolicyConfig::default());
    let tools = office_registry();
    let a = agent(&db, &router, &exec, &gate, &tools, Some(plan.id.clone()));
    let s = SessionStore::new(&db).create("t", &now).unwrap();
    let r = a.run_turn(&s, "按计划整理", &now).unwrap();
    assert!(
        matches!(&r.stop, StopReason::PlanDeviation(m) if m.contains("2 consecutive")),
        "got {:?}",
        r.stop
    );
    assert_eq!(
        PlanStore::new(&db).get(&plan.id).unwrap().unwrap().status,
        PlanStatus::NeedsReapproval
    );
}

#[test]
fn unbound_and_inactive_plans_run_as_before() {
    let (db, exec) = env();
    let now = now();
    let plan = approved_plan(&db, &exec, &now);
    let gate = Gatekeeper::new(PolicyConfig::default());
    let tools = office_registry();
    // No plan bound: an off-plan write is nobody's drift to flag.
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "memory_add", json!({"text": "私自记的"}))]),
            ChatResponse::text("做完了"),
            // Turn-end completeness check intercepts the first finish.
            ChatResponse::text("做完了"),
        ],
    ));
    let router = Router::single(model);
    let a = agent(&db, &router, &exec, &gate, &tools, None);
    let s = SessionStore::new(&db).create("t", &now).unwrap();
    let r = a.run_turn(&s, "随便记点", &now).unwrap();
    assert_eq!(r.stop, StopReason::Answered);
    assert!(r.plan.is_none());
    // A draft plan named: it cannot anchor the turn, and it authorizes
    // nothing either: the write is refused, and the plan is left alone.
    let draft = PlanStore::new(&db)
        .create("草稿任务", "", "m", steps(), true, &now)
        .unwrap();
    assert_eq!(draft.status, PlanStatus::Draft);
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "memory_add", json!({"text": "私自记的"}))]),
            ChatResponse::text("做完了"),
            // Turn-end completeness check intercepts the first finish.
            ChatResponse::text("做完了"),
        ],
    ));
    let router = Router::single(model);
    let a = agent(&db, &router, &exec, &gate, &tools, Some(draft.id.clone()));
    let s = SessionStore::new(&db).create("t2", &now).unwrap();
    let r = a.run_turn(&s, "随便记点", &now).unwrap();
    assert_eq!(r.stop, StopReason::Answered);
    assert!(r.plan.is_none());
    assert_eq!(
        PlanStore::new(&db).get(&draft.id).unwrap().unwrap().status,
        PlanStatus::Draft,
        "an inactive plan is never flagged by a turn"
    );
    assert_eq!(
        PlanStore::new(&db).get(&plan.id).unwrap().unwrap().status,
        PlanStatus::Approved,
        "the approved plan was never bound here"
    );
    // A missing plan id binds to nothing.
    let model = Arc::new(ScriptedModel::ok("m", vec![ChatResponse::text("做完了")]));
    let router = Router::single(model);
    let a = agent(&db, &router, &exec, &gate, &tools, Some("plan_nope".into()));
    let s = SessionStore::new(&db).create("t3", &now).unwrap();
    let r = a.run_turn(&s, "hi", &now).unwrap();
    assert_eq!(r.stop, StopReason::Answered);
    assert!(r.plan.is_none());
}
