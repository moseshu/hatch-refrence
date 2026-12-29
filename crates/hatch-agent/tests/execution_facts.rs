//! The turn loop reads what a call did from dispatch's facts, for any
//! tool: a write that succeeded is not repeated, a write whose outcome is
//! unknown is neither forgotten nor replayed (in any later turn either,
//! until the user settles it), a plan step is finished only by a call
//! that ran, a write the bound plan does not name never takes effect, a
//! tool search is not drift, the class a call was planned under decides
//! whether it needs evidence, and each plan step is carried out at most
//! once per plan version (across conversations, and through approvals
//! that are rechecked against the plan when decided and before running).
//! A new plan version (an edit, a local replan) voids what the old one
//! authorized and keeps the operations of the steps it does not change;
//! a retry of a step is never carried out as another identical step.
//!
//! Every tool here is a stand-in with no mail or calendar meaning.

use hatch_agent::{Agent, AgentConfig, SessionStore, StopReason, TurnReport};
use hatch_core::time::now;
use hatch_core::{Error, Result};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Router, ToolCall, ToolSpec};
use hatch_plan::verification::VerificationStore;
use hatch_plan::{
    pending_plan_approval, replan_local, PlanApproveExecutor, PlanStep, PlanStore, ReplanStep,
    RiskLevel, StepEdit, StepStatus,
};
use hatch_policy::{ActionClass, ApprovalQueue, NewApproval};
use hatch_test_support::agent::{call, Harness};
use hatch_office::office_registry;
use hatch_tools::{
    execute_approved, ActionExecutor, CurrentVersion, ExecContext, ExecOutcome, ExecutorRegistry,
    PlannedAction, Tool, ToolContext, ToolOutput,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// The verification mode is read from the environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// A direct write that counts its runs and ends the same way each time.
struct Ledger {
    runs: Arc<AtomicUsize>,
    ending: fn() -> Result<ToolOutput>,
}

impl Tool for Ledger {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ledger_record".into(),
            description: "Record an entry in the team ledger.".into(),
            parameters: json!({"type": "object", "properties": {"entry": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::WriteFile
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        (self.ending)()
    }
}

/// A tool whose static class says "read" but whose plan says what a
/// particular call does, the way a page action can be a look or a submit.
struct GridApply;

impl Tool for GridApply {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grid_apply".into(),
            description: "Look at or change a shared grid.".into(),
            parameters: json!({"type": "object", "properties": {"mode": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::ReadPersonal
    }
    fn plan(&self, args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        let class = if args["mode"] == "change" {
            ActionClass::WriteFile
        } else {
            ActionClass::ReadPersonal
        };
        Ok(PlannedAction {
            class: Some(class),
            summary: "grid".into(),
            ..Default::default()
        })
    }
    fn call(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Ok(ToolOutput::system(format!("grid {} done", args["mode"])))
    }
}

/// A write that always goes through an approval; the default autonomy
/// for its class approves and runs it at once.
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
            idempotency_key: format!("board:{}:{}", ctx.origin, args["cell"]),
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

struct BoardExec {
    runs: Arc<AtomicUsize>,
}

impl ActionExecutor for BoardExec {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["board"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "board_set"
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok("cell set".into())
    }
}

fn harness(ending: fn() -> Result<ToolOutput>) -> (Harness, Arc<AtomicUsize>) {
    let runs = Arc::new(AtomicUsize::new(0));
    let mut h = Harness::new();
    h.tools = office_registry()
        .with(Arc::new(Ledger {
            runs: runs.clone(),
            ending,
        }))
        .with(Arc::new(GridApply))
        .with(Arc::new(Board));
    (h, runs)
}

fn quoted_envelope() -> Result<ToolOutput> {
    Ok(ToolOutput::system(
        r#"Saved. The importer log it describes reads {"isError": true} for empty batches."#,
    ))
}

fn unknown_outcome() -> Result<ToolOutput> {
    Err(Error::UnknownOutcome(
        "the ledger timed out after accepting the write".into(),
    ))
}

/// Run one turn of scripted steps with verification off, then answer.
fn run(h: &Harness, steps: Vec<Vec<ToolCall>>, config: AgentConfig) -> (TurnReport, String) {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    let mut script: Vec<ChatResponse> = steps.into_iter().map(ChatResponse::calls).collect();
    script.push(ChatResponse::text("好了。"));
    script.push(ChatResponse::text("好了。"));
    let model = Arc::new(ScriptedModel::ok("m", script));
    h.run(Router::single(model), config, "记一笔 Q3 结账")
}

/// One turn in an existing session, so later turns see what earlier
/// ones left behind.
fn turn_in(h: &Harness, session: &str, steps: Vec<Vec<ToolCall>>) -> TurnReport {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    let mut script: Vec<ChatResponse> = steps.into_iter().map(ChatResponse::calls).collect();
    script.push(ChatResponse::text("好了。"));
    script.push(ChatResponse::text("好了。"));
    let router = Router::single(Arc::new(ScriptedModel::ok("m", script)));
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: quiet(),
    };
    agent.run_turn(session, "记一笔 Q3 结账", &now()).unwrap()
}

fn quiet() -> AgentConfig {
    AgentConfig {
        completeness_check: false,
        ..Default::default()
    }
}

/// Direct-effect intents for the session: (phase, output).
fn intents(h: &Harness, session: &str) -> Vec<(String, String)> {
    VerificationStore::new(&h.db)
        .records(&format!("chat:{session}"))
        .unwrap()
        .into_iter()
        .filter(|(key, _, _)| key.starts_with("direct:"))
        .map(|(_, _, r)| (r.phase, r.output))
        .collect()
}

fn record(id: &str) -> ToolCall {
    call(id, "ledger_record", json!({"entry": "Q3 close"}))
}

#[test]
fn a_successful_write_that_quotes_an_error_runs_once() {
    let (h, runs) = harness(quoted_envelope);
    let (_r, s) = run(&h, vec![vec![record("1")], vec![record("2")]], quiet());
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "the identical write must not run again"
    );
    assert!(
        h.tool_result(&s, "2").contains("exactly duplicates"),
        "{}",
        h.tool_result(&s, "2")
    );
    let kept = intents(&h, &s);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, "executed");
}

#[test]
fn a_write_with_an_unknown_outcome_stays_open_and_is_not_replayed() {
    let (h, runs) = harness(unknown_outcome);
    let (_r, s) = run(&h, vec![vec![record("1")], vec![record("2")]], quiet());
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "a possibly applied write must not be replayed"
    );
    assert!(
        h.tool_result(&s, "2")
            .contains("may already have taken effect"),
        "{}",
        h.tool_result(&s, "2")
    );
    // The intent is kept, marked unknown: the action awaits
    // reconciliation instead of disappearing.
    let kept = intents(&h, &s);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, "unknown");
}

#[test]
fn an_unknown_write_is_not_replayed_in_a_later_turn_until_the_user_settles_it() {
    let (h, runs) = harness(unknown_outcome);
    let session = SessionStore::new(&h.db).create("t", &now()).unwrap();
    turn_in(&h, &session, vec![vec![record("1")]]);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // A new turn, same conversation: the identical write is still held.
    turn_in(&h, &session, vec![vec![record("2")]]);
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "a possibly applied write must not be replayed in a later turn"
    );
    let held = h.tool_result(&session, "2");
    assert!(
        held.contains("unknown_outcome") && held.contains("settle"),
        "{held}"
    );
    // A different action is a new, independent operation and runs.
    turn_in(
        &h,
        &session,
        vec![vec![call(
            "3",
            "ledger_record",
            json!({"entry": "Q4 close"}),
        )]],
    );
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    // Once the user says the first one did not apply, it may run again.
    let store = VerificationStore::new(&h.db);
    let owner = format!("chat:{session}");
    let open = store.open_direct(Some(&owner)).unwrap();
    assert_eq!(open.len(), 2, "{open:?}");
    let first = open
        .iter()
        .find(|o| o.contract.contains("Q3 close"))
        .unwrap();
    assert!(store
        .settle_open(&owner, &first.key, false, "", &now())
        .unwrap());
    turn_in(&h, &session, vec![vec![record("4")]]);
    assert_eq!(runs.load(Ordering::SeqCst), 3);
}

#[test]
fn an_unknown_write_does_not_hold_another_conversation() {
    let (h, runs) = harness(unknown_outcome);
    let first = SessionStore::new(&h.db).create("t", &now()).unwrap();
    let other = SessionStore::new(&h.db).create("t", &now()).unwrap();
    turn_in(&h, &first, vec![vec![record("1")]]);
    turn_in(&h, &other, vec![vec![record("2")]]);
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[test]
fn settling_an_unknown_write_as_applied_keeps_it_for_checking() {
    let (h, runs) = harness(unknown_outcome);
    let session = SessionStore::new(&h.db).create("t", &now()).unwrap();
    turn_in(&h, &session, vec![vec![record("1")]]);
    let store = VerificationStore::new(&h.db);
    let owner = format!("chat:{session}");
    let key = store.open_direct(Some(&owner)).unwrap()[0].key.clone();
    assert!(store
        .settle_open(&owner, &key, true, "seen in the ledger", &now())
        .unwrap());
    // Settled once: a second account of it changes nothing.
    assert!(!store.settle_open(&owner, &key, false, "", &now()).unwrap());
    let kept = intents(&h, &session);
    assert_eq!(
        kept,
        vec![("executed".to_string(), "seen in the ledger".to_string())]
    );
    // It keeps its identity: until it is verified, the same write is not
    // run again.
    turn_in(&h, &session, vec![vec![record("2")]]);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "an applied write ran again");
    let held = h.tool_result(&session, "2");
    assert!(held.contains("reconciled by the user as applied"), "{held}");
}

#[test]
fn a_running_action_cannot_be_reconciled_until_it_is_known_to_be_gone() {
    use hatch_plan::verification::{DirectBegin, Executed, VerificationMode};
    let h = Harness::new();
    let store = VerificationStore::new(&h.db);
    let (owner, key, t) = ("chat:live", "direct:live", now());
    let args = json!({"entry": "Q3 close"});
    let contract = json!({"tool": "ledger_record", "arguments": args}).to_string();
    let begun = store
        .begin_direct(
            owner,
            key,
            "ledger_record",
            &args,
            &contract,
            VerificationMode::Enforce,
            &t,
        )
        .unwrap();
    assert_eq!(begun, DirectBegin::Started);
    // A second runner of the same action is held off while it runs.
    let again = store
        .begin_direct(
            owner,
            "direct:other",
            "ledger_record",
            &args,
            &contract,
            VerificationMode::Enforce,
            &t,
        )
        .unwrap();
    assert!(
        matches!(again, DirectBegin::Held(ref o) if o.key == key && o.phase == "dispatching"),
        "{again:?}"
    );
    // Running: neither released nor reconciled, so its receipt still lands.
    assert!(!store
        .settle_open(owner, key, false, "premature", &t)
        .unwrap());
    assert!(!store
        .settle_open(owner, key, true, "premature", &t)
        .unwrap());
    store
        .executed(&Executed {
            owner,
            version: 0,
            step: key,
            output: "ok",
            receipt: "",
            approval: "",
            now: &t,
        })
        .unwrap();
    // A run whose process was lost: the user marks it interrupted, then
    // reconciles it.
    let lost = "direct:lost";
    let other = json!({"entry": "Q4 close"});
    store
        .begin_direct(
            owner,
            lost,
            "ledger_record",
            &other,
            &contract,
            VerificationMode::Enforce,
            &t,
        )
        .unwrap();
    assert!(!store.settle_open(owner, lost, false, "", &t).unwrap());
    assert!(store.interrupted(owner, lost, &t).unwrap());
    assert!(store.settle_open(owner, lost, false, "", &t).unwrap());
}

#[test]
fn a_write_that_reports_a_failure_after_part_of_it_landed_is_not_replayed() {
    fn partial() -> Result<ToolOutput> {
        Ok(ToolOutput::system(
            r#"{"isError":true,"message":"first item written, second failed"}"#,
        ))
    }
    let (h, runs) = harness(partial);
    let (_r, s) = run(&h, vec![vec![record("1")], vec![record("2")]], quiet());
    assert_eq!(runs.load(Ordering::SeqCst), 1, "a partial write ran again");
    let kept = intents(&h, &s);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, "unknown");
}

#[test]
fn a_transient_failure_of_a_write_is_not_retried_blindly() {
    fn flaky() -> Result<ToolOutput> {
        Err(Error::Connector("ledger service unavailable (503)".into()))
    }
    let (h, runs) = harness(flaky);
    let (_r, s) = run(&h, vec![vec![record("1")], vec![record("2")]], quiet());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(intents(&h, &s)[0].0, "unknown");
}

#[test]
fn a_write_that_declares_it_did_not_attempt_may_be_retried() {
    fn refused() -> Result<ToolOutput> {
        Err(Error::not_attempted("entry is empty"))
    }
    let (h, runs) = harness(refused);
    let (_r, s) = run(&h, vec![vec![record("1")], vec![record("2")]], quiet());
    assert_eq!(
        runs.load(Ordering::SeqCst),
        2,
        "a write that did not attempt anything may be retried"
    );
    assert!(intents(&h, &s).is_empty(), "{:?}", intents(&h, &s));
}

#[test]
fn an_ordinary_error_from_inside_a_write_is_not_replayed() {
    // A batch write: the first entry landed, the second was invalid. The
    // tool's error kind says nothing about what landed before it.
    fn partial() -> Result<ToolOutput> {
        Err(Error::Invalid("entry 2 of 2 is invalid".into()))
    }
    fn declared() -> Result<ToolOutput> {
        Err(Error::PartiallyApplied("entry 1 of 2 written".into()))
    }
    for ending in [partial as fn() -> Result<ToolOutput>, declared] {
        let (h, runs) = harness(ending);
        let (_r, s) = run(&h, vec![vec![record("1")], vec![record("2")]], quiet());
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the write was replayed");
        let phases: Vec<String> = intents(&h, &s).into_iter().map(|(p, _)| p).collect();
        assert_eq!(phases, vec!["unknown"]);
    }
}

#[test]
fn the_planned_class_decides_whether_a_call_needs_evidence() {
    let (h, _) = harness(quoted_envelope);
    let change = call("1", "grid_apply", json!({"mode": "change"}));
    let look = call("2", "grid_apply", json!({"mode": "look"}));
    let (_r, s) = run(&h, vec![vec![change], vec![look]], quiet());
    // Only the call planned as a write is recorded as a direct effect,
    // although the tool's static class says "read".
    let kept = intents(&h, &s);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(kept[0].1.contains("change"), "{kept:?}");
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

/// A harness whose turns are bound to an approved plan with these steps.
fn planned(steps: Vec<PlanStep>) -> (Harness, AgentConfig) {
    let (h, config, _) = planned_counting(steps);
    (h, config)
}

/// [`planned`], with the counts of ledger writes and board executions.
fn planned_counting(
    steps: Vec<PlanStep>,
) -> (Harness, AgentConfig, (Arc<AtomicUsize>, Arc<AtomicUsize>)) {
    planned_ending(quoted_envelope, steps)
}

/// [`planned_counting`], with the ledger write ending as `ending`.
fn planned_ending(
    ending: fn() -> Result<ToolOutput>,
    steps: Vec<PlanStep>,
) -> (Harness, AgentConfig, (Arc<AtomicUsize>, Arc<AtomicUsize>)) {
    let (mut h, ledger) = harness(ending);
    let board = Arc::new(AtomicUsize::new(0));
    h.exec = ExecutorRegistry::new()
        .with(Arc::new(PlanApproveExecutor::new("test")))
        .with(Arc::new(BoardExec {
            runs: board.clone(),
        }));
    let t = now();
    let plan = PlanStore::new(&h.db)
        .create("整理资料", "资料齐整", "m", steps, false, &t)
        .unwrap();
    let entry = pending_plan_approval(&h.db, &plan.id).unwrap().unwrap();
    ApprovalQueue::new(&h.db)
        .decide(&entry.id, true, "ok", &t)
        .unwrap();
    let out = execute_approved(&h.db, &h.exec, &entry.id, &t).unwrap();
    assert!(matches!(out, ExecOutcome::Executed(_)), "{out:?}");
    let config = AgentConfig {
        plan_id: Some(plan.id),
        ..quiet()
    };
    (h, config, (ledger, board))
}

#[test]
fn a_step_matched_by_a_call_that_ran_nothing_stays_uncovered() {
    // The plan names a tool this registry does not have: the calls match
    // the steps but run nothing.
    let args_a = json!({"path": "a.md"});
    let args_b = json!({"path": "b.md"});
    let (h, config) = planned(vec![
        step("s1", "archive_read", args_a.clone()),
        step("s2", "archive_read", args_b.clone()),
    ]);
    let (r, _) = run(
        &h,
        vec![
            vec![call("1", "archive_read", args_a)],
            vec![call("2", "archive_read", args_b)],
        ],
        config,
    );
    let p = r.plan.expect("bound turn reports coverage");
    assert!(p.covered.is_empty(), "{p:?}");
    assert_eq!(p.uncovered, vec!["s1", "s2"]);
    assert!(p.drift.is_none(), "{p:?}");
}

#[test]
fn an_intercepted_duplicate_does_not_finish_an_identical_step() {
    let args = json!({"query": "q3"});
    let (h, config) = planned(vec![
        step("s1", "memory_search", args.clone()),
        step("s2", "memory_search", args.clone()),
    ]);
    // The second identical call is intercepted as a duplicate: it ran
    // nothing, so it cannot finish the second step.
    let (r, s) = run(
        &h,
        vec![
            vec![call("1", "memory_search", args.clone())],
            vec![call("2", "memory_search", args)],
        ],
        config,
    );
    assert!(
        h.tool_result(&s, "2").contains("exactly duplicates"),
        "{}",
        h.tool_result(&s, "2")
    );
    let p = r.plan.expect("bound turn reports coverage");
    assert_eq!(p.covered, vec!["s1"]);
    assert_eq!(p.uncovered, vec!["s2"]);
}

#[test]
fn searching_for_tools_is_not_drift() {
    let (h, config) = planned(vec![step("s1", "memory_search", json!({"query": "q3"}))]);
    let (r, _) = run(
        &h,
        vec![
            vec![call("1", "find_tool", json!({"query": "archive"}))],
            vec![call("2", "find_tool", json!({"query": "grid"}))],
            vec![call("3", "memory_search", json!({"query": "q3"}))],
        ],
        config,
    );
    assert_eq!(r.stop, StopReason::Answered, "{:?}", r.stop);
    let p = r.plan.expect("bound turn reports coverage");
    assert!(p.drift.is_none() && p.off_plan.is_empty(), "{p:?}");
    assert_eq!(p.covered, vec!["s1"]);
}

#[test]
fn a_direct_write_the_plan_does_not_name_never_runs() {
    let (h, config, (ledger, _)) = planned_counting(vec![step(
        "s1",
        "ledger_record",
        json!({"entry": "Q3 close"}),
    )]);
    let (r, s) = run(
        &h,
        vec![vec![call(
            "1",
            "ledger_record",
            json!({"entry": "Q4 close"}),
        )]],
        config,
    );
    assert_eq!(ledger.load(Ordering::SeqCst), 0, "off-plan write ran");
    assert!(
        matches!(r.stop, StopReason::PlanDeviation(_)),
        "{:?}",
        r.stop
    );
    assert!(
        h.tool_result(&s, "1")
            .contains("not a step of the approved plan"),
        "{}",
        h.tool_result(&s, "1")
    );
    assert!(intents(&h, &s).is_empty(), "{:?}", intents(&h, &s));
}

#[test]
fn a_call_planned_as_a_look_cannot_be_turned_into_a_change() {
    let (h, config) = planned(vec![step("s1", "grid_apply", json!({"mode": "look"}))]);
    let (r, s) = run(
        &h,
        vec![vec![call("1", "grid_apply", json!({"mode": "change"}))]],
        config,
    );
    let out = h.tool_result(&s, "1");
    assert!(!out.contains("done"), "the change ran: {out}");
    assert!(
        matches!(r.stop, StopReason::PlanDeviation(_)),
        "{:?}",
        r.stop
    );
    assert!(intents(&h, &s).is_empty(), "{:?}", intents(&h, &s));
}

#[test]
fn an_off_plan_write_is_not_queued_or_auto_approved() {
    let (h, config, (_, board)) =
        planned_counting(vec![step("s1", "board_set", json!({"cell": "A1"}))]);
    let (r, _) = run(
        &h,
        vec![vec![call("1", "board_set", json!({"cell": "B2"}))]],
        config,
    );
    assert_eq!(
        board.load(Ordering::SeqCst),
        0,
        "off-plan approval executed"
    );
    let queued: Vec<_> = ApprovalQueue::new(&h.db)
        .list(None)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == "board_set")
        .collect();
    assert!(queued.is_empty(), "{queued:?}");
    assert!(
        matches!(r.stop, StopReason::PlanDeviation(_)),
        "{:?}",
        r.stop
    );
}

#[test]
fn an_on_plan_write_through_an_approval_runs_and_finishes_its_step() {
    let (h, config, (_, board)) =
        planned_counting(vec![step("s1", "board_set", json!({"cell": "A1"}))]);
    let (r, _) = run(
        &h,
        vec![vec![call("1", "board_set", json!({"cell": "A1"}))]],
        config,
    );
    assert_eq!(board.load(Ordering::SeqCst), 1);
    assert_eq!(r.stop, StopReason::Answered, "{:?}", r.stop);
    let p = r.plan.expect("bound turn reports coverage");
    assert_eq!(p.covered, vec!["s1"]);
}

#[test]
fn a_repeated_search_is_still_a_search() {
    let (h, config) = planned(vec![step("s1", "memory_search", json!({"query": "q3"}))]);
    let find = |id: &str| call(id, "find_tool", json!({"query": "abc"}));
    let (r, s) = run(
        &h,
        vec![vec![find("1")], vec![find("2")], vec![find("3")]],
        config,
    );
    assert!(
        h.tool_result(&s, "3").contains("exactly duplicates"),
        "{}",
        h.tool_result(&s, "3")
    );
    assert!(
        !matches!(r.stop, StopReason::PlanDeviation(_)),
        "{:?}",
        r.stop
    );
    let p = r.plan.expect("bound turn reports coverage");
    assert!(p.drift.is_none() && p.off_plan.is_empty(), "{p:?}");
    assert_eq!(p.uncovered, vec!["s1"]);
}

#[test]
fn a_read_after_a_write_with_an_unknown_outcome_runs_again() {
    let (h, _) = harness(unknown_outcome);
    let look = |id: &str| call(id, "memory_search", json!({"query": "Q3 close"}));
    let (_r, s) = run(
        &h,
        vec![vec![look("1")], vec![record("2")], vec![look("3")]],
        quiet(),
    );
    assert!(
        !h.tool_result(&s, "3").contains("exactly duplicates"),
        "the readback was intercepted: {}",
        h.tool_result(&s, "3")
    );
}

/// One more turn of `session`, bound as `config` says.
fn turn_with(
    h: &Harness,
    session: &str,
    steps: Vec<Vec<ToolCall>>,
    config: AgentConfig,
) -> TurnReport {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    let mut script: Vec<ChatResponse> = steps.into_iter().map(ChatResponse::calls).collect();
    script.push(ChatResponse::text("好了。"));
    script.push(ChatResponse::text("好了。"));
    let router = Router::single(Arc::new(ScriptedModel::ok("m", script)));
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config,
    };
    agent.run_turn(session, "记一笔 Q3 结账", &now()).unwrap()
}

/// The seventh audit's P1-1, three ways. Two steps of a plan that
/// authorize the same action are two operations: once the first has
/// taken effect, a new call carries out the second, under its own
/// approval and receipt.
#[test]
fn two_identical_steps_are_each_carried_out_once_the_first_took_effect() {
    let (h, config, (_, board)) = planned_counting(vec![
        step("s1", "board_set", json!({"cell": "A1"})),
        step("s2", "board_set", json!({"cell": "A1"})),
    ]);
    let set = |id: &str| call(id, "board_set", json!({"cell": "A1"}));
    let (r, s) = run(&h, vec![vec![set("1")]], config.clone());
    assert_eq!(board.load(Ordering::SeqCst), 1);
    assert_eq!(r.plan.expect("coverage").covered, vec!["s1"]);
    let r = turn_with(&h, &s, vec![vec![set("2")]], config.clone());
    assert_eq!(board.load(Ordering::SeqCst), 2);
    let p = r.plan.expect("coverage");
    assert_eq!(p.covered, vec!["s1", "s2"], "{p:?}");
    let claims = hatch_policy::StepClaims::new(&h.db);
    let scope = hatch_policy::plan_scope(config.plan_id.as_deref().unwrap());
    let (a, b) = (
        claims.step(&scope, 1, "s1").unwrap().unwrap(),
        claims.step(&scope, 1, "s2").unwrap().unwrap(),
    );
    assert_ne!(a.approval_id, b.approval_id, "one approval answered for both");
    // Both steps done: a third call is neither run nor queued.
    turn_with(&h, &s, vec![vec![set("3")]], config);
    assert_eq!(board.load(Ordering::SeqCst), 2);
}

/// The same call again (same conversation, same call id) is a replay of
/// the operation it already carried out, not the next identical step.
#[test]
fn the_same_call_again_does_not_carry_out_the_next_identical_step() {
    let (h, config, (_, board)) = planned_counting(vec![
        step("s1", "board_set", json!({"cell": "A1"})),
        step("s2", "board_set", json!({"cell": "A1"})),
    ]);
    let set = |id: &str| call(id, "board_set", json!({"cell": "A1"}));
    let (_, s) = run(&h, vec![vec![set("1")]], config.clone());
    let r = turn_with(&h, &s, vec![vec![set("1")]], config);
    assert_eq!(board.load(Ordering::SeqCst), 1, "a replay ran as the next step");
    let p = r.plan.expect("coverage");
    assert_eq!(p.covered, vec!["s1"], "{p:?}");
    assert_eq!(p.uncovered, vec!["s2"], "{p:?}");
}

/// A write whose effect is unknown is never retried as the next identical
/// step: from another conversation, the same request is that operation
/// again, held until it is reconciled.
#[test]
fn a_retry_after_an_unknown_outcome_does_not_take_the_next_identical_step() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) = planned_ending(
        unknown_outcome,
        vec![
            step("s1", "ledger_record", entry.clone()),
            step("s2", "ledger_record", entry.clone()),
        ],
    );
    run(&h, vec![vec![call("1", "ledger_record", entry.clone())]], config.clone());
    assert_eq!(ledger.load(Ordering::SeqCst), 1);
    let (r, s) = run(&h, vec![vec![call("2", "ledger_record", entry)]], config.clone());
    assert_eq!(
        ledger.load(Ordering::SeqCst),
        1,
        "the retry was carried out as the second step"
    );
    assert!(
        h.tool_result(&s, "2").contains("unknown outcome"),
        "{}",
        h.tool_result(&s, "2")
    );
    let p = r.plan.expect("coverage");
    assert_eq!(p.unsettled, vec!["s1"], "{p:?}");
    assert_eq!(p.uncovered, vec!["s2"], "{p:?}");
    let scope = hatch_policy::plan_scope(config.plan_id.as_deref().unwrap());
    assert!(hatch_policy::StepClaims::new(&h.db)
        .step(&scope, 1, "s2")
        .unwrap()
        .is_none());
}

#[test]
fn an_approval_from_before_the_plan_was_approved_finishes_no_step() {
    let (h, config, (_, board)) =
        planned_counting(vec![step("s1", "board_set", json!({"cell": "A1"}))]);
    // The identical action ran once, before this plan version existed.
    let (_, s) = run(
        &h,
        vec![vec![call("1", "board_set", json!({"cell": "A1"}))]],
        quiet(),
    );
    assert_eq!(board.load(Ordering::SeqCst), 1);
    h.db.conn()
        .execute(
            "UPDATE approvals SET created_at = '2020-01-01T00:00:00Z' WHERE kind = 'board_set'",
            [],
        )
        .unwrap();
    // Same conversation origin, so the proposal finds that approval.
    let config = AgentConfig {
        origin: Some(format!("chat:{s}")),
        ..config
    };
    let (r, _) = run(
        &h,
        vec![vec![call("2", "board_set", json!({"cell": "A1"}))]],
        config,
    );
    assert_eq!(board.load(Ordering::SeqCst), 1);
    let p = r.plan.expect("bound turn reports coverage");
    assert!(p.covered.is_empty(), "{p:?}");
    assert_eq!(p.uncovered, vec!["s1"]);
}

/// A third-party change that always waits for the user's approval.
struct Quota;

impl Tool for Quota {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "quota_raise".into(),
            description: "Raise a team's storage quota.".into(),
            parameters: json!({"type": "object", "properties": {"to": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::ThirdPartyCall
    }
    fn plan(&self, _args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        Ok(PlannedAction {
            class: Some(ActionClass::ThirdPartyCall),
            summary: "quota".into(),
            ..Default::default()
        })
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Err(Error::Invalid("runs via approval".into()))
    }
    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        Ok(Some(NewApproval {
            idempotency_key: format!("quota:{}:{}", ctx.origin, args["to"]),
            kind: "quota_raise".into(),
            class: ActionClass::ThirdPartyCall,
            title: "raise a quota".into(),
            preview: args.to_string(),
            payload: args.clone(),
            reasons: vec![],
            origin: ctx.origin.clone(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        }))
    }
}

struct QuotaExec {
    runs: Arc<AtomicUsize>,
    reply: fn() -> Result<String>,
}

impl ActionExecutor for QuotaExec {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["quota"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "quota_raise"
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        (self.reply)()
    }
}

fn raised() -> Result<String> {
    Ok("quota raised".into())
}

/// [`planned_counting`] with the approval-gated quota tool, and the
/// plan's id; the count is of quota executions.
fn planned_quota(steps: Vec<PlanStep>) -> (Harness, AgentConfig, String, Arc<AtomicUsize>) {
    planned_quota_replying(raised, steps)
}

/// [`planned_quota`], with the executor replying `reply`.
fn planned_quota_replying(
    reply: fn() -> Result<String>,
    steps: Vec<PlanStep>,
) -> (Harness, AgentConfig, String, Arc<AtomicUsize>) {
    let (mut h, config, _) = planned_counting(steps);
    let runs = Arc::new(AtomicUsize::new(0));
    h.tools = std::mem::take(&mut h.tools).with(Arc::new(Quota));
    h.exec = ExecutorRegistry::new()
        .with(Arc::new(PlanApproveExecutor::new("test")))
        .with(Arc::new(QuotaExec {
            runs: runs.clone(),
            reply,
        }));
    let plan_id = config.plan_id.clone().unwrap();
    (h, config, plan_id, runs)
}

fn quota_approvals(h: &Harness) -> Vec<hatch_policy::Approval> {
    ApprovalQueue::new(&h.db)
        .list(None)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == "quota_raise")
        .collect()
}

#[test]
fn a_named_plan_that_cannot_authorize_refuses_every_write() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) =
        planned_counting(vec![step("s1", "ledger_record", entry.clone())]);
    let plan_id = config.plan_id.clone().unwrap();
    PlanStore::new(&h.db)
        .flag_deviation(&plan_id, "drifted", &now())
        .unwrap();
    let (_, s) = run(
        &h,
        vec![vec![call("1", "ledger_record", entry.clone())]],
        config,
    );
    assert_eq!(
        ledger.load(Ordering::SeqCst),
        0,
        "a flagged plan authorized a write"
    );
    assert!(
        h.tool_result(&s, "1").contains("cannot authorize actions"),
        "{}",
        h.tool_result(&s, "1")
    );
    // A plan that does not exist does not turn the turn into plain chat.
    let missing = AgentConfig {
        plan_id: Some("plan-that-does-not-exist".into()),
        ..quiet()
    };
    let (_, s) = run(&h, vec![vec![call("1", "ledger_record", entry)]], missing);
    assert_eq!(
        ledger.load(Ordering::SeqCst),
        0,
        "a missing plan authorized a write"
    );
    assert!(
        h.tool_result(&s, "1").contains("does not exist"),
        "{}",
        h.tool_result(&s, "1")
    );
}

#[test]
fn a_step_without_arguments_does_not_authorize_a_write_with_arguments() {
    let (h, config, (ledger, _)) = planned_counting(vec![step("s1", "ledger_record", json!({}))]);
    let (_, s) = run(
        &h,
        vec![vec![call(
            "1",
            "ledger_record",
            json!({"entry": "anything"}),
        )]],
        config,
    );
    assert_eq!(
        ledger.load(Ordering::SeqCst),
        0,
        "an empty step authorized a write"
    );
    assert!(
        h.tool_result(&s, "1")
            .contains("not a step of the approved plan"),
        "{}",
        h.tool_result(&s, "1")
    );
}

#[test]
fn a_plan_step_is_carried_out_once_across_conversations() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) =
        planned_counting(vec![step("s1", "ledger_record", entry.clone())]);
    let (r, _) = run(
        &h,
        vec![vec![call("1", "ledger_record", entry.clone())]],
        config.clone(),
    );
    assert_eq!(ledger.load(Ordering::SeqCst), 1);
    assert_eq!(r.plan.expect("coverage").covered, vec!["s1"]);
    // Another conversation bound to the same plan version.
    let (r, s) = run(&h, vec![vec![call("1", "ledger_record", entry)]], config);
    assert_eq!(ledger.load(Ordering::SeqCst), 1, "the step ran twice");
    assert!(
        h.tool_result(&s, "1").contains("already carried out"),
        "{}",
        h.tool_result(&s, "1")
    );
    // Its progress is the plan's, not just this turn's calls.
    let p = r.plan.expect("coverage");
    assert_eq!(p.covered, vec!["s1"], "{p:?}");
    assert!(p.uncovered.is_empty(), "{p:?}");
}

#[test]
fn a_step_waiting_for_approval_is_not_proposed_again_elsewhere() {
    let to = json!({"to": "40"});
    let (h, config, _, runs) = planned_quota(vec![step("s1", "quota_raise", to.clone())]);
    let (r, _) = run(
        &h,
        vec![vec![call("1", "quota_raise", to.clone())]],
        config.clone(),
    );
    assert_eq!(r.approvals.len(), 1, "{:?}", r.approvals);
    // The approval carries its plan step from the moment it exists.
    let held = hatch_policy::StepClaims::new(&h.db)
        .for_approval(&r.approvals[0])
        .unwrap()
        .expect("bound to its step");
    assert_eq!(
        (held.step_id.as_str(), held.status),
        ("s1", hatch_policy::ClaimStatus::Awaiting)
    );
    let (_, s) = run(&h, vec![vec![call("1", "quota_raise", to)]], config);
    assert!(
        h.tool_result(&s, "1").contains("waiting for approval"),
        "{}",
        h.tool_result(&s, "1")
    );
    assert_eq!(quota_approvals(&h).len(), 1);
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[test]
fn an_approval_given_after_the_plan_lost_its_approval_never_runs() {
    let to = json!({"to": "40"});
    let (h, config, plan_id, runs) = planned_quota(vec![step("s1", "quota_raise", to.clone())]);
    let (r, _) = run(&h, vec![vec![call("1", "quota_raise", to)]], config);
    let id = r.approvals.first().cloned().expect("queued");
    PlanStore::new(&h.db)
        .flag_deviation(&plan_id, "drifted", &now())
        .unwrap();
    let q = ApprovalQueue::new(&h.db);
    assert_eq!(
        q.decide(&id, true, "ok", &now()).unwrap(),
        hatch_policy::ApprovalStatus::Invalidated
    );
    // An invalidated approval is refused outright: nothing runs.
    let out = execute_approved(&h.db, &h.exec, &id, &now());
    assert!(
        matches!(&out, Err(Error::Invalid(m)) if m.contains("invalidated")),
        "{out:?}"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0, "the stale approval ran");
}

#[test]
fn an_approved_action_is_voided_if_the_plan_changes_before_it_runs() {
    let to = json!({"to": "40"});
    let (h, config, plan_id, runs) = planned_quota(vec![step("s1", "quota_raise", to.clone())]);
    let (r, _) = run(&h, vec![vec![call("1", "quota_raise", to)]], config);
    let id = r.approvals.first().cloned().expect("queued");
    let q = ApprovalQueue::new(&h.db);
    assert_eq!(
        q.decide(&id, true, "ok", &now()).unwrap(),
        hatch_policy::ApprovalStatus::Approved
    );
    // The plan changes between the user's approval and the run.
    PlanStore::new(&h.db)
        .flag_deviation(&plan_id, "drifted", &now())
        .unwrap();
    let out = execute_approved(&h.db, &h.exec, &id, &now()).unwrap();
    assert!(matches!(out, ExecOutcome::Invalidated(_)), "{out:?}");
    assert_eq!(runs.load(Ordering::SeqCst), 0, "the stale approval ran");
    assert_eq!(
        q.get(&id).unwrap().status,
        hatch_policy::ApprovalStatus::Invalidated
    );
}

fn plan_deps(h: &Harness) -> hatch_plan::RunDeps<'_> {
    hatch_plan::RunDeps {
        db: &h.db,
        registry: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        tz: chrono_tz::Tz::UTC,
        user_email: "alex@corp.example".into(),
        workspace_root: None,
        snapshot_root: None,
        verify: None,
        output_map: None,
        user_name: "Alex".into(),
        lease_fence: None,
        grade: None,
        acceptance_enforce: Default::default(),
    }
}

/// Run the plan the way `hatch plan run` does, with verification off.
fn run_plan(h: &Harness, plan_id: &str) -> hatch_plan::RunReport {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    hatch_plan::run_plan(&plan_deps(h), plan_id, &now()).unwrap()
}

#[test]
fn a_step_carried_out_in_chat_is_not_carried_out_again_by_a_plan_run() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) =
        planned_counting(vec![step("s1", "ledger_record", entry.clone())]);
    let plan_id = config.plan_id.clone().unwrap();
    run(&h, vec![vec![call("1", "ledger_record", entry)]], config);
    assert_eq!(ledger.load(Ordering::SeqCst), 1);
    run_plan(&h, &plan_id);
    assert_eq!(
        ledger.load(Ordering::SeqCst),
        1,
        "the plan run repeated the step"
    );
}

#[test]
fn a_step_a_plan_run_carried_out_is_not_carried_out_again_in_chat() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) = planned_counting(vec![
        step("s1", "ledger_record", entry.clone()),
        step("s2", "memory_search", json!({"query": "q3"})),
    ]);
    let plan_id = config.plan_id.clone().unwrap();
    let state = hatch_policy::StepClaims::new(&h.db);
    run_plan(&h, &plan_id);
    assert_eq!(ledger.load(Ordering::SeqCst), 1);
    let scope = hatch_policy::plan_scope(&plan_id);
    assert_eq!(
        state.step(&scope, 1, "s1").unwrap().map(|c| c.status),
        Some(hatch_policy::ClaimStatus::Done)
    );
    run(&h, vec![vec![call("1", "ledger_record", entry)]], config);
    assert_eq!(
        ledger.load(Ordering::SeqCst),
        1,
        "the chat repeated the step"
    );
}

#[test]
fn an_error_reply_through_an_approval_leaves_its_step_unsettled() {
    fn partial() -> Result<String> {
        Ok(r#"{"isError":true,"message":"partial"}"#.into())
    }
    let to = json!({"to": "40"});
    let (h, config, _, runs) =
        planned_quota_replying(partial, vec![step("s1", "quota_raise", to.clone())]);
    let (r, _) = run(
        &h,
        vec![vec![call("1", "quota_raise", to.clone())]],
        config.clone(),
    );
    let id = r.approvals.first().cloned().expect("queued");
    ApprovalQueue::new(&h.db)
        .decide(&id, true, "ok", &now())
        .unwrap();
    execute_approved(&h.db, &h.exec, &id, &now()).unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // Every consumer reads the same conclusion: not done, not free.
    assert_eq!(
        ApprovalQueue::new(&h.db).effect(&id).unwrap(),
        hatch_policy::ActionEffect::Uncertain
    );
    let claim = hatch_policy::StepClaims::new(&h.db)
        .for_approval(&id)
        .unwrap()
        .unwrap();
    assert_eq!(claim.status, hatch_policy::ClaimStatus::Unknown);
    let (r, s) = run(&h, vec![vec![call("1", "quota_raise", to)]], config.clone());
    let p = r.plan.expect("coverage");
    assert_eq!(p.unsettled, vec!["s1"], "{p:?}");
    assert!(p.covered.is_empty(), "{p:?}");
    assert!(
        h.tool_result(&s, "1").contains("unknown outcome"),
        "{}",
        h.tool_result(&s, "1")
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // Reconciled as not applied, the step is free and the same action
    // may be proposed again, under a new key.
    ApprovalQueue::new(&h.db)
        .reconcile(&id, false, "checked with the supplier", &now())
        .unwrap();
    assert!(hatch_policy::StepClaims::new(&h.db)
        .for_approval(&id)
        .unwrap()
        .is_none());
    let (r, _) = run(
        &h,
        vec![vec![call("1", "quota_raise", json!({"to": "40"}))]],
        config,
    );
    assert_eq!(r.approvals.len(), 1, "{:?}", r.approvals);
    assert_ne!(r.approvals[0], id, "proposed again under a new key");
}

#[test]
fn reconciling_a_direct_write_settles_its_plan_step() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) = planned_ending(
        unknown_outcome,
        vec![step("s1", "ledger_record", entry.clone())],
    );
    let plan_id = config.plan_id.clone().unwrap();
    let (_, s) = run(
        &h,
        vec![vec![call("1", "ledger_record", entry.clone())]],
        config.clone(),
    );
    assert_eq!(ledger.load(Ordering::SeqCst), 1);
    let scope = hatch_policy::plan_scope(&plan_id);
    let claims = hatch_policy::StepClaims::new(&h.db);
    assert_eq!(
        claims.step(&scope, 1, "s1").unwrap().map(|c| c.status),
        Some(hatch_policy::ClaimStatus::Unknown)
    );
    // The intent record and the step share one execution.
    let open = VerificationStore::new(&h.db)
        .open_direct(Some(&format!("chat:{s}")))
        .unwrap();
    let key = open[0].key.clone();
    let execution = claims.step(&scope, 1, "s1").unwrap().unwrap().execution_id;
    assert_eq!(
        hatch_tools::execution::execution_of_intent(&key),
        Some(execution.as_str())
    );
    // The user checked: it did not land. One reconciliation settles the
    // intent record and the step together.
    let (subject, _) =
        hatch_plan::reconcile::reconcile(&h.db, &key, None, false, "checked", &now()).unwrap();
    assert_eq!(subject, execution);
    assert!(VerificationStore::new(&h.db)
        .open_direct(Some(&format!("chat:{s}")))
        .unwrap()
        .is_empty());
    assert!(claims.step(&scope, 1, "s1").unwrap().is_none());
    // So the step may be carried out again.
    run(&h, vec![vec![call("1", "ledger_record", entry)]], config);
    assert_eq!(ledger.load(Ordering::SeqCst), 2);
}

fn error_envelope() -> Result<ToolOutput> {
    Ok(ToolOutput::system(
        r#"{"isError":true,"message":"partial"}"#,
    ))
}

/// The fifth audit's P0-3: a plan run reads a direct write that replied
/// with an error envelope from dispatch's facts, not its text, and with
/// verification off it is still not done: the step waits for a user's
/// account, which a plan run's execution can be given by its id.
#[test]
fn a_plan_run_holds_a_direct_write_with_an_unknown_effect_in_any_mode() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) =
        planned_ending(error_envelope, vec![step("s1", "ledger_record", entry)]);
    let plan_id = config.plan_id.clone().unwrap();
    let report = run_plan(&h, &plan_id);
    assert_eq!(report.outcome, hatch_plan::RunOutcome::StoppedOnFailure);
    assert!(report.steps[0].ambiguous, "{:?}", report.steps);
    assert_eq!(ledger.load(Ordering::SeqCst), 1);
    let scope = hatch_policy::plan_scope(&plan_id);
    let held = hatch_policy::StepClaims::new(&h.db)
        .step(&scope, 1, "s1")
        .unwrap()
        .unwrap();
    assert_eq!(held.status, hatch_policy::ClaimStatus::Unknown);
    // Listed for reconciliation although the plan run kept no intent.
    let open = hatch_plan::reconcile::unsettled(&h.db).unwrap();
    assert!(
        open.iter().any(|u| u.subject == held.execution_id),
        "{open:?}"
    );
    // A second run neither repeats it nor calls it done.
    let again = run_plan(&h, &plan_id);
    assert_eq!(again.outcome, hatch_plan::RunOutcome::StoppedOnFailure);
    assert_eq!(
        ledger.load(Ordering::SeqCst),
        1,
        "the unknown write was replayed"
    );
    // Reconciled as not applied, the next run carries the step out again.
    hatch_plan::reconcile::reconcile(&h.db, &held.execution_id, None, false, "checked", &now())
        .unwrap();
    run_plan(&h, &plan_id);
    assert_eq!(ledger.load(Ordering::SeqCst), 2);
}

/// The fifth audit's P1-3: an approval the user rejected is read as
/// rejected by every entry point. The chat turn sees the step as not
/// done; a plan run does not report it as waiting, and does not propose
/// the rejected action again on its own.
#[test]
fn a_rejected_approval_is_read_the_same_way_by_every_entry_point() {
    let to = json!({"to": "40"});
    let (h, config, plan_id, runs) = planned_quota(vec![step("s1", "quota_raise", to.clone())]);
    let (r, _) = run(&h, vec![vec![call("1", "quota_raise", to)]], config.clone());
    let id = r.approvals.first().cloned().expect("queued");
    ApprovalQueue::new(&h.db)
        .decide(&id, false, "not now", &now())
        .unwrap();
    let (r, _) = run(&h, vec![], config);
    if let Some(p) = r.plan {
        assert!(p.covered.is_empty() && p.awaiting.is_empty(), "{p:?}");
    }
    let progress = hatch_policy::StepClaims::new(&h.db)
        .progress(&hatch_policy::plan_scope(&plan_id), 1)
        .unwrap();
    assert!(
        progress.is_empty(),
        "a rejected step reads as held: {progress:?}"
    );
    let report = run_plan(&h, &plan_id);
    assert_eq!(
        report.outcome,
        hatch_plan::RunOutcome::StoppedOnFailure,
        "{:?}",
        report.steps
    );
    assert_eq!(
        quota_approvals(&h).len(),
        1,
        "the rejected action was proposed again"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

/// The fifth audit's P1-2 path end to end: an approval-gated step a plan
/// run queued replies with an error; the run holds it; reconciling it by
/// the approval lets the next run propose it again.
#[test]
fn a_plan_step_whose_approval_ended_unknown_resumes_after_reconciliation() {
    fn partial() -> Result<String> {
        Ok(r#"{"isError":true,"message":"partial"}"#.into())
    }
    let to = json!({"to": "40"});
    let (h, _, plan_id, runs) =
        planned_quota_replying(partial, vec![step("s1", "quota_raise", to)]);
    let first = run_plan(&h, &plan_id);
    assert_eq!(
        first.outcome,
        hatch_plan::RunOutcome::PausedAwaitingApproval
    );
    let id = quota_approvals(&h)[0].id.clone();
    ApprovalQueue::new(&h.db)
        .decide(&id, true, "ok", &now())
        .unwrap();
    execute_approved(&h.db, &h.exec, &id, &now()).unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let held = run_plan(&h, &plan_id);
    assert_eq!(held.outcome, hatch_plan::RunOutcome::StoppedOnFailure);
    assert!(held.steps[0].ambiguous, "{:?}", held.steps);
    let (subject, _) =
        hatch_plan::reconcile::reconcile(&h.db, &id, None, false, "checked", &now()).unwrap();
    assert_eq!(subject, id);
    let next = run_plan(&h, &plan_id);
    assert_eq!(
        next.outcome,
        hatch_plan::RunOutcome::PausedAwaitingApproval,
        "{:?}",
        next.steps
    );
    assert_eq!(
        quota_approvals(&h).len(),
        2,
        "proposed again under a new key"
    );
}

fn approve_and_run(h: &Harness, id: &str) {
    assert_eq!(
        ApprovalQueue::new(&h.db)
            .decide(id, true, "ok", &now())
            .unwrap(),
        hatch_policy::ApprovalStatus::Approved
    );
    let out = execute_approved(&h.db, &h.exec, id, &now()).unwrap();
    assert!(matches!(out, ExecOutcome::Executed(_)), "{out:?}");
}

/// The sixth audit's P0-1: two steps of one plan that each authorize the
/// same action are two operations. Each is reviewed and run on its own;
/// the first one's approval and receipt never finish the second.
#[test]
fn two_identical_steps_are_each_approved_and_run_once() {
    let to = json!({"to": "40"});
    let (h, _, plan_id, runs) = planned_quota(vec![
        step("s1", "quota_raise", to.clone()),
        step("s2", "quota_raise", to),
    ]);
    let first = run_plan(&h, &plan_id);
    assert_eq!(first.outcome, hatch_plan::RunOutcome::PausedAwaitingApproval);
    let a = quota_approvals(&h)[0].id.clone();
    approve_and_run(&h, &a);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let second = run_plan(&h, &plan_id);
    assert_eq!(
        second.outcome,
        hatch_plan::RunOutcome::PausedAwaitingApproval,
        "the second step was finished by the first one's receipt: {:?}",
        second.steps
    );
    let approvals = quota_approvals(&h);
    assert_eq!(approvals.len(), 2, "{approvals:?}");
    let b = approvals
        .iter()
        .find(|x| x.id != a)
        .map(|x| x.id.clone())
        .unwrap();
    let claims = hatch_policy::StepClaims::new(&h.db);
    assert_eq!(claims.for_approval(&a).unwrap().unwrap().step_id, "s1");
    assert_eq!(claims.for_approval(&b).unwrap().unwrap().step_id, "s2");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    approve_and_run(&h, &b);
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    let done = run_plan(&h, &plan_id);
    assert_eq!(
        done.outcome,
        hatch_plan::RunOutcome::Completed,
        "{:?}",
        done.steps
    );
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    // A run after completion proposes nothing more.
    assert_eq!(quota_approvals(&h).len(), 2);
}

/// A quota executor whose version check is slow enough for the plan to
/// lose its approval meanwhile: reading the version flags the plan.
struct DriftingQuotaExec {
    runs: Arc<AtomicUsize>,
    plan_id: String,
}

impl ActionExecutor for DriftingQuotaExec {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["quota"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "quota_raise"
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        raised()
    }
    fn current_version(&self, _payload: &Value, ctx: &ExecContext) -> CurrentVersion {
        PlanStore::new(ctx.db)
            .flag_deviation(&self.plan_id, "changed while the version was read", &ctx.now)
            .unwrap();
        CurrentVersion::Unbound
    }
}

/// The sixth audit's P0-2: the plan loses its approval while the
/// executor reads the tool's version (after its first authority check).
/// The final admission, made with the attempt itself, sees it: the
/// approval is voided and nothing is attempted or recorded as attempted.
#[test]
fn an_approval_whose_plan_changes_while_its_version_is_read_never_runs() {
    let to = json!({"to": "40"});
    let (mut h, config, plan_id, runs) =
        planned_quota(vec![step("s1", "quota_raise", to.clone())]);
    h.exec = ExecutorRegistry::new()
        .with(Arc::new(PlanApproveExecutor::new("test")))
        .with(Arc::new(DriftingQuotaExec {
            runs: runs.clone(),
            plan_id: plan_id.clone(),
        }));
    let (r, _) = run(&h, vec![vec![call("1", "quota_raise", to)]], config);
    let id = r.approvals.first().cloned().expect("queued");
    let q = ApprovalQueue::new(&h.db);
    assert_eq!(
        q.decide(&id, true, "ok", &now()).unwrap(),
        hatch_policy::ApprovalStatus::Approved
    );
    let out = execute_approved(&h.db, &h.exec, &id, &now()).unwrap();
    assert!(matches!(out, ExecOutcome::Invalidated(_)), "{out:?}");
    assert_eq!(runs.load(Ordering::SeqCst), 0, "the stale approval ran");
    let a = q.get(&id).unwrap();
    assert_eq!(a.status, hatch_policy::ApprovalStatus::Invalidated);
    assert_eq!(
        hatch_policy::ActionLedger::new(&h.db)
            .status(&a.idempotency_key)
            .unwrap(),
        None,
        "an attempt was recorded for an approval that never ran"
    );
}

/// The sixth audit's P1-1: a direct write under a plan settles its intent
/// record and its step claim in one transaction. Storage failing part-way
/// leaves both as they were (running), never one settled and the other
/// not; the user declares it interrupted and reconciles both at once.
#[test]
fn a_direct_write_settles_its_intent_and_its_step_together() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) =
        planned_ending(unknown_outcome, vec![step("s1", "ledger_record", entry.clone())]);
    let plan_id = config.plan_id.clone().unwrap();
    h.db.conn()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_unknown BEFORE UPDATE ON verification_runs \
             WHEN NEW.phase = 'unknown' \
             BEGIN SELECT RAISE(ABORT, 'storage interrupted'); END;",
        )
        .unwrap();
    let session = hatch_agent::SessionStore::new(&h.db)
        .create("t", &now())
        .unwrap();
    {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("HATCH_VERIFICATION_MODE", "off");
        let script = vec![
            ChatResponse::calls(vec![call("1", "ledger_record", entry)]),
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
        // Whether the turn reports the storage failure or not, what it
        // left must be consistent.
        let _ = agent.run_turn(&session, "记一笔 Q3 结账", &now());
    }
    assert_eq!(ledger.load(Ordering::SeqCst), 1);
    let scope = hatch_policy::plan_scope(&plan_id);
    let claims = hatch_policy::StepClaims::new(&h.db);
    let held = claims.step(&scope, 1, "s1").unwrap().expect("step held");
    assert_eq!(held.status, hatch_policy::ClaimStatus::Claimed);
    let owner = format!("chat:{session}");
    let open = VerificationStore::new(&h.db).open_direct(Some(&owner)).unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].phase, "dispatching");
    h.db.conn().execute_batch("DROP TRIGGER fail_unknown").unwrap();
    // Running, so it is not reconciled directly…
    assert!(hatch_plan::reconcile::reconcile(
        &h.db,
        &held.execution_id,
        None,
        false,
        "checked",
        &now()
    )
    .is_err());
    // …but once declared interrupted, one account settles both.
    hatch_plan::reconcile::interrupted(&h.db, &held.execution_id, None, &now()).unwrap();
    let (_, done) = hatch_plan::reconcile::reconcile(
        &h.db,
        &held.execution_id,
        None,
        false,
        "checked",
        &now(),
    )
    .unwrap();
    assert_eq!(done, hatch_policy::Reconciled::Settled);
    assert!(claims.step(&scope, 1, "s1").unwrap().is_none());
    assert!(VerificationStore::new(&h.db)
        .open_direct(Some(&owner))
        .unwrap()
        .is_empty());
    assert!(hatch_plan::reconcile::unsettled(&h.db).unwrap().is_empty());
}

/// The sixth audit's P1-2: the user reconciles an approval-gated step as
/// not applied before the plan run that queued it resumes. The resumed
/// run does not wait on the old approval again: it proposes the step anew.
#[test]
fn a_step_reconciled_before_its_plan_resumes_is_proposed_again() {
    fn partial() -> Result<String> {
        Ok(r#"{"isError":true,"message":"partial"}"#.into())
    }
    let to = json!({"to": "40"});
    let (h, _, plan_id, runs) =
        planned_quota_replying(partial, vec![step("s1", "quota_raise", to)]);
    let first = run_plan(&h, &plan_id);
    assert_eq!(first.outcome, hatch_plan::RunOutcome::PausedAwaitingApproval);
    let id = quota_approvals(&h)[0].id.clone();
    ApprovalQueue::new(&h.db)
        .decide(&id, true, "ok", &now())
        .unwrap();
    execute_approved(&h.db, &h.exec, &id, &now()).unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // Reconciled straight away, with the plan still waiting on `id`.
    hatch_plan::reconcile::reconcile(&h.db, &id, None, false, "checked", &now()).unwrap();
    let step = PlanStore::new(&h.db).get(&plan_id).unwrap().unwrap().steps[0].clone();
    assert_eq!(step.status, StepStatus::Pending, "{step:?}");
    let next = run_plan(&h, &plan_id);
    assert_eq!(
        next.outcome,
        hatch_plan::RunOutcome::PausedAwaitingApproval,
        "{:?}",
        next.steps
    );
    let approvals = quota_approvals(&h);
    assert_eq!(approvals.len(), 2, "{approvals:?}");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // The same account again changes nothing and does not undo the new
    // proposal.
    let (_, again) =
        hatch_plan::reconcile::reconcile(&h.db, &id, None, false, "checked", &now()).unwrap();
    assert_eq!(again, hatch_policy::Reconciled::AlreadySettled);
    let step = PlanStore::new(&h.db).get(&plan_id).unwrap().unwrap().steps[0].clone();
    assert_eq!(step.status, StepStatus::AwaitingApproval, "{step:?}");
}

/// Approve the plan's pending version the way the user does.
fn approve_plan(h: &Harness, plan_id: &str) {
    let t = now();
    let entry = pending_plan_approval(&h.db, plan_id)
        .unwrap()
        .expect("the new version waits for approval");
    ApprovalQueue::new(&h.db)
        .decide(&entry.id, true, "ok", &t)
        .unwrap();
    let out = execute_approved(&h.db, &h.exec, &entry.id, &t).unwrap();
    assert!(matches!(out, ExecOutcome::Executed(_)), "{out:?}");
}

fn plan_version(h: &Harness, plan_id: &str) -> u64 {
    PlanStore::new(&h.db).get(plan_id).unwrap().unwrap().version
}

/// The seventh audit's P0-1: an edit commits a new plan version, so an
/// approval proposed under the old one (by a chat turn or a plan run)
/// never runs once the edited plan is approved again, whether it was
/// approved before the edit or after; and the plan run proposes the
/// edited action instead of finishing the step with the old receipt.
#[test]
fn an_approval_from_before_an_edit_never_runs_under_the_edited_plan() {
    for (via_runner, approve_first) in [(false, true), (false, false), (true, true), (true, false)] {
        let (h, config, plan_id, runs) =
            planned_quota(vec![step("s1", "quota_raise", json!({"to": "40"}))]);
        if via_runner {
            let first = run_plan(&h, &plan_id);
            assert_eq!(first.outcome, hatch_plan::RunOutcome::PausedAwaitingApproval);
            // A paused run leaves the plan executing; it is stopped to be edited.
            PlanStore::new(&h.db).set_running(&plan_id, false, &now()).unwrap();
        } else {
            run(&h, vec![vec![call("1", "quota_raise", json!({"to": "40"}))]], config);
        }
        let old = quota_approvals(&h)[0].id.clone();
        let q = ApprovalQueue::new(&h.db);
        if approve_first {
            assert_eq!(
                q.decide(&old, true, "ok", &now()).unwrap(),
                hatch_policy::ApprovalStatus::Approved
            );
        }
        let edited = PlanStore::new(&h.db)
            .edit_step(
                &plan_id,
                "s1",
                StepEdit {
                    arguments: Some(json!({"to": "90"})),
                    ..Default::default()
                },
                &now(),
            )
            .unwrap();
        assert_eq!(edited.version, 2);
        assert_eq!(
            q.get(&old).unwrap().status,
            hatch_policy::ApprovalStatus::Invalidated,
            "via_runner={via_runner} approve_first={approve_first}"
        );
        approve_plan(&h, &plan_id);
        if !approve_first {
            let _ = q.decide(&old, true, "ok", &now());
        }
        let out = execute_approved(&h.db, &h.exec, &old, &now());
        assert!(
            !matches!(out, Ok(ExecOutcome::Executed(_)) | Ok(ExecOutcome::AlreadyDone(_))),
            "via_runner={via_runner} approve_first={approve_first}: {out:?}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0, "the old approval ran");
        let resumed = run_plan(&h, &plan_id);
        assert_eq!(
            resumed.outcome,
            hatch_plan::RunOutcome::PausedAwaitingApproval,
            "the edited step was finished by the old receipt: {:?}",
            resumed.steps
        );
        let waiting: Vec<_> = quota_approvals(&h)
            .into_iter()
            .filter(|a| a.status == hatch_policy::ApprovalStatus::Pending)
            .collect();
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert_eq!(waiting[0].payload, json!({"to": "90"}));
        approve_and_run(&h, &waiting[0].id);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        let done = run_plan(&h, &plan_id);
        assert_eq!(done.outcome, hatch_plan::RunOutcome::Completed, "{:?}", done.steps);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}

/// An edit of a step whose effect is unknown is refused, and nothing
/// moves: the new definition must not run while the old one may have
/// taken effect.
#[test]
fn a_step_with_an_unknown_effect_cannot_be_edited() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) =
        planned_ending(unknown_outcome, vec![step("s1", "ledger_record", entry)]);
    let plan_id = config.plan_id.clone().unwrap();
    run_plan(&h, &plan_id);
    assert_eq!(ledger.load(Ordering::SeqCst), 1);
    // The run left the plan executing: stop it the way a user pauses it.
    PlanStore::new(&h.db).set_running(&plan_id, false, &now()).unwrap();
    let err = PlanStore::new(&h.db)
        .edit_step(
            &plan_id,
            "s1",
            StepEdit {
                arguments: Some(json!({"entry": "Q4 close"})),
                ..Default::default()
            },
            &now(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("s1"), "{err}");
    assert_eq!(plan_version(&h, &plan_id), 1);
}

/// Replan only `step`, with new arguments.
fn replan_only(h: &Harness, plan_id: &str, step: &str, args: Value) -> hatch_plan::PlanDiff {
    replan_local(
        &h.db,
        plan_id,
        plan_version(h, plan_id),
        &[ReplanStep {
            step_id: step.into(),
            edit: Some(StepEdit {
                arguments: Some(args),
                ..Default::default()
            }),
        }],
        "the source changed",
        &now(),
    )
    .unwrap()
}

/// The seventh audit's P0-2: a local replan that leaves a write step
/// unchanged keeps that step's operation under the new version, so it is
/// carried out at most once whichever entry point did it and however it
/// ended: a chat write that took effect, a chat write with an unknown
/// effect, a plan-run write with an unknown effect. Neither a resumed
/// plan run nor a chat turn under the new version runs it again.
#[test]
fn a_local_replan_never_repeats_an_unchanged_write() {
    let entry = json!({"entry": "Q3 close"});
    type Ending = (&'static str, fn() -> Result<ToolOutput>);
    let endings: [Ending; 3] = [
        ("chat", quoted_envelope),
        ("chat", unknown_outcome),
        ("plan", unknown_outcome),
    ];
    for (by, ending) in endings {
        let (h, config, (ledger, _)) = planned_ending(
            ending,
            vec![
                step("s1", "ledger_record", entry.clone()),
                step("s2", "memory_search", json!({"query": "q3"})),
            ],
        );
        let plan_id = config.plan_id.clone().unwrap();
        if by == "chat" {
            run(&h, vec![vec![call("1", "ledger_record", entry.clone())]], config.clone());
        } else {
            run_plan(&h, &plan_id);
        }
        assert_eq!(ledger.load(Ordering::SeqCst), 1);
        let scope = hatch_policy::plan_scope(&plan_id);
        let claims = hatch_policy::StepClaims::new(&h.db);
        let before = claims.step(&scope, 1, "s1").unwrap().expect("s1 held");
        let diff = replan_only(&h, &plan_id, "s2", json!({"query": "q4"}));
        assert_eq!(diff.unchanged_ids(), vec!["s1"]);
        approve_plan(&h, &plan_id);
        // The same operation, not a copy: its identity carried over.
        let after = claims.step(&scope, 2, "s1").unwrap().expect("s1 carried");
        assert_eq!(after.execution_id, before.execution_id);
        assert_eq!(after.status, before.status);
        run_plan(&h, &plan_id);
        run(&h, vec![vec![call("9", "ledger_record", entry.clone())]], config.clone());
        assert_eq!(
            ledger.load(Ordering::SeqCst),
            1,
            "{by} write ending {:?} ran again after the replan",
            before.status
        );
    }
}

/// A write whose effect is unknown cannot itself be replanned until it is
/// reconciled: the replan is refused and the plan stays at its version.
#[test]
fn a_write_with_an_unknown_effect_is_not_replanned_before_it_is_reconciled() {
    let entry = json!({"entry": "Q3 close"});
    let (h, config, (ledger, _)) =
        planned_ending(unknown_outcome, vec![step("s1", "ledger_record", entry)]);
    let plan_id = config.plan_id.clone().unwrap();
    run_plan(&h, &plan_id);
    let err = replan_local(
        &h.db,
        &plan_id,
        1,
        &[ReplanStep {
            step_id: "s1".into(),
            edit: None,
        }],
        "retry",
        &now(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("s1"), "{err}");
    assert_eq!(plan_version(&h, &plan_id), 1);
    run_plan(&h, &plan_id);
    assert_eq!(ledger.load(Ordering::SeqCst), 1);
}
