//! An action carried out, or attempted with an unknown outcome, is not
//! carried out again by a later turn, a later entry or a model's word
//! (thirteenth audit P0-1, P0-2). The tools are stand-ins with no mail or
//! calendar meaning: a team ledger written directly, and a team board
//! written through approvals its class lets run at once.
//!
//! * A write that took effect in a conversation is not applied again when
//!   the same conversation is later bound to a plan naming it, whatever
//!   the call id and however the tool is reached.
//! * The operation marker is never part of the action: valid, empty,
//!   malformed or naming nothing, it cannot make a held write look new.
//! * A declared separate operation is refused while an attempt at the
//!   action has an unknown outcome, and otherwise always waits for the
//!   user; with the protocol off it is ignored and never taught.
//! * Each run of a recurring origin is an operation of its own, so a
//!   recurring job is not locked out of its daily write.
//! * A plan step refused because of such a write was never attempted
//!   (fifteenth audit P0-1): it is blocked by that write, not given an
//!   unknown attempt of its own, and no account of it (in any order, from
//!   chat or a plan run) releases it to write again while that write took
//!   effect or is unknown.
//! * Nor does a new plan version (sixteenth audit P0-1): the step kept,
//!   reset or redefined as the same action still waits on that write,
//!   from a plan run, a chat turn or a bridged call; only a step redefined
//!   as another action is free of it.

use hatch_agent::{Agent, AgentConfig, SessionStore, TurnReport};
use hatch_core::time::now;
use hatch_core::{Error, Result};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Router, ToolCall, ToolSpec};
use hatch_plan::{
    pending_plan_approval, replan_local, PlanApproveExecutor, PlanStep, PlanStore, ReplanStep,
    RiskLevel, StepEdit, StepStatus,
};
use hatch_plan::reconcile::{reconcile, unsettled};
use hatch_plan::verification::VerificationStore;
use hatch_plan::{RunOutcome, RunReport};
use hatch_policy::{
    ActionClass, ApprovalQueue, ApprovalStatus, ClaimStatus, NewApproval, StepClaims,
};
use hatch_test_support::agent::{call, Harness};
use hatch_office::office_registry;
use hatch_tools::operation::{SEPARATE_FROM_ARG, SEPARATE_OPERATIONS_ENV};
use hatch_tools::{
    execute_approved, ActionExecutor, ExecContext, ExecOutcome, ExecutorRegistry, PlannedAction,
    Tool, ToolContext, ToolOutput,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// The verification mode and the separate-operation switch are read from
// the environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

const ENTRY: &str = "Q3 close";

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

/// Sets one cell of the team board through an approval.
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

struct BoardExec {
    runs: Arc<AtomicUsize>,
    ending: fn() -> Result<String>,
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
        (self.ending)()
    }
}

fn recorded() -> Result<ToolOutput> {
    Ok(ToolOutput::system("recorded"))
}

fn timed_out() -> Result<ToolOutput> {
    Err(Error::UnknownOutcome(
        "the ledger timed out after accepting the write".into(),
    ))
}

fn cell_set() -> Result<String> {
    Ok("cell set".into())
}

fn cell_timed_out() -> Result<String> {
    Err(Error::UnknownOutcome(
        "the board timed out after accepting the write".into(),
    ))
}

/// A harness with the ledger ending as `ledger` and the board as `board`,
/// and the counts of each one's runs.
fn harness(
    ledger: fn() -> Result<ToolOutput>,
    board: fn() -> Result<String>,
) -> (Harness, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let (ledger_runs, board_runs) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut h = Harness::new();
    h.tools = office_registry()
        .with(Arc::new(Ledger {
            runs: ledger_runs.clone(),
            ending: ledger,
        }))
        .with(Arc::new(Board));
    h.exec = ExecutorRegistry::new()
        .with(Arc::new(PlanApproveExecutor::new("test")))
        .with(Arc::new(BoardExec {
            runs: board_runs.clone(),
            ending: board,
        }));
    (h, ledger_runs, board_runs)
}

fn quiet() -> AgentConfig {
    AgentConfig {
        completeness_check: false,
        ..Default::default()
    }
}

/// An approved plan with one step: record `ENTRY` in the ledger.
fn bound_plan(h: &Harness) -> AgentConfig {
    let t = now();
    let step = PlanStep {
        id: "s1".into(),
        title: "record the entry".into(),
        tool: "ledger_record".into(),
        arguments: json!({"entry": ENTRY}),
        files: vec![],
        expected: "the entry is recorded".into(),
        risk: RiskLevel::Low,
        status: StepStatus::Pending,
        output: String::new(),
        approval_id: None,
    };
    let plan = PlanStore::new(&h.db)
        .create("记账", "Q3 结账已记录", "m", vec![step], false, &t)
        .unwrap();
    let entry = pending_plan_approval(&h.db, &plan.id).unwrap().unwrap();
    ApprovalQueue::new(&h.db)
        .decide(&entry.id, true, "ok", &t)
        .unwrap();
    let out = execute_approved(&h.db, &h.exec, &entry.id, &t).unwrap();
    assert!(matches!(out, ExecOutcome::Executed(_)), "{out:?}");
    AgentConfig {
        plan_id: Some(plan.id),
        ..quiet()
    }
}

/// One turn in `session`: each inner list is one model step. `protocol`
/// switches the separate-operation protocol on for the turn.
fn turn(
    h: &Harness,
    session: &str,
    steps: Vec<Vec<ToolCall>>,
    config: AgentConfig,
    protocol: bool,
) -> TurnReport {
    try_turn(h, session, steps, config, protocol).unwrap()
}

fn try_turn(
    h: &Harness,
    session: &str,
    steps: Vec<Vec<ToolCall>>,
    config: AgentConfig,
    protocol: bool,
) -> Result<TurnReport> {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    if protocol {
        std::env::set_var(SEPARATE_OPERATIONS_ENV, "1");
    } else {
        std::env::remove_var(SEPARATE_OPERATIONS_ENV);
    }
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
    agent.run_turn(session, "记一笔 Q3 结账", &now())
}

/// The latest result for `call_id` in `session` (call ids repeat across
/// turns).
fn last_result(h: &Harness, session: &str, call_id: &str) -> String {
    SessionStore::new(&h.db)
        .transcript(session)
        .unwrap()
        .into_iter()
        .rev()
        .find(|r| r.tool_call_id.as_deref() == Some(call_id))
        .map(|r| r.content)
        .unwrap_or_default()
}

fn session(h: &Harness) -> String {
    SessionStore::new(&h.db).create("t", &now()).unwrap()
}

/// The ledger write, with `extra` arguments, called directly or through
/// the bridge.
fn ledger(id: &str, extra: Value, bridged: bool) -> ToolCall {
    let mut args = json!({"entry": ENTRY});
    if let (Some(args), Some(extra)) = (args.as_object_mut(), extra.as_object()) {
        args.extend(extra.clone());
    }
    if bridged {
        call(id, "use_tool", json!({"name": "ledger_record", "arguments": args}))
    } else {
        call(id, "ledger_record", args)
    }
}

fn board(id: &str, extra: Value) -> ToolCall {
    let mut args = json!({"cell": "A1"});
    if let (Some(args), Some(extra)) = (args.as_object_mut(), extra.as_object()) {
        args.extend(extra.clone());
    }
    call(id, "board_set", args)
}

/// P0-1: a write that took effect in chat is not applied again by the
/// same conversation once a plan naming it is bound, and does not finish
/// the plan's step either.
#[test]
fn a_write_done_in_chat_is_not_done_again_once_a_plan_is_bound() {
    for (case, later) in [
        ("same call id", ledger("1", json!({}), false)),
        ("new call id", ledger("2", json!({}), false)),
        ("bridged", ledger("2", json!({}), true)),
    ] {
        let (h, runs, _) = harness(recorded, cell_set);
        let plan = bound_plan(&h);
        let s = session(&h);
        turn(&h, &s, vec![vec![ledger("1", json!({}), false)]], quiet(), false);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "{case}");
        let id = later.id.clone();
        let r = turn(&h, &s, vec![vec![later]], plan.clone(), false);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "{case}: the write was applied again");
        let reply = last_result(&h, &s, &id);
        assert!(reply.contains("already carried out"), "{case}: {reply}");
        let p = r.plan.expect("a bound turn reports coverage");
        assert!(p.covered.is_empty(), "{case}: {p:?}");
        // Nothing ran for the step: it is blocked by the chat write, and
        // has no attempt of its own to reconcile.
        let scope = hatch_policy::plan_scope(plan.plan_id.as_deref().unwrap());
        let claims = StepClaims::new(&h.db);
        let held = claims.step(&scope, 1, "s1").unwrap().expect("the step is held");
        assert_eq!(held.status, ClaimStatus::Blocked, "{case}");
        assert!(held.blocked_by.starts_with("direct:"), "{case}: {held:?}");
        assert!(claims.unsettled().unwrap().is_empty(), "{case}: a fake attempt");
    }
}

/// P0-2.1: a marker that names nothing, is empty or is not a text is
/// taken off before anything judges the call, so a write with an unknown
/// outcome stays held, directly and through the bridge.
#[test]
fn an_operation_marker_never_makes_a_held_write_look_new() {
    for bridged in [false, true] {
        for marker in [json!("apr_missing"), json!(""), json!(false)] {
            let case = format!("bridged={bridged} marker={marker}");
            let (h, runs, _) = harness(timed_out, cell_set);
            let s = session(&h);
            turn(&h, &s, vec![vec![ledger("1", json!({}), false)]], quiet(), true);
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{case}");
            let marked = ledger("2", json!({SEPARATE_FROM_ARG: marker}), bridged);
            turn(&h, &s, vec![vec![marked]], quiet(), true);
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{case}: the held write ran again");
            let reply = last_result(&h, &s, "2");
            assert!(reply.contains("unknown_outcome"), "{case}: {reply}");
        }
    }
}

/// P0-2.1 within one turn: the marked call is the identical call again.
#[test]
fn a_marker_in_the_same_turn_is_still_the_same_call() {
    let (h, runs, _) = harness(recorded, cell_set);
    let s = session(&h);
    turn(
        &h,
        &s,
        vec![
            vec![ledger("1", json!({}), false)],
            vec![ledger("2", json!({SEPARATE_FROM_ARG: false}), false)],
        ],
        quiet(),
        true,
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(last_result(&h, &s, "2").contains("exactly duplicates"), "{}", last_result(&h, &s, "2"));
}

/// P0-2.2: an approval whose outcome is unknown is never run again under
/// a declaration naming it, even where the class would run it unasked.
#[test]
fn a_declaration_cannot_rerun_an_action_whose_outcome_is_unknown() {
    let (h, _, runs) = harness(recorded, cell_timed_out);
    let s = session(&h);
    turn(&h, &s, vec![vec![board("1", json!({}))]], quiet(), true);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // A failed run reports no approval to the turn: find it in the queue.
    let q = ApprovalQueue::new(&h.db);
    let boards: Vec<_> = q.list(None).unwrap().into_iter().filter(|a| a.kind == "board_set").collect();
    assert_eq!(boards.len(), 1, "{boards:?}");
    let held = boards[0].id.clone();
    assert_eq!(boards[0].status, ApprovalStatus::NeedsReview);
    let again = turn(&h, &s, vec![vec![board("2", json!({SEPARATE_FROM_ARG: held}))]], quiet(), true);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the unknown action ran again");
    assert!(again.approvals.is_empty(), "{:?}", again.approvals);
    let reply = last_result(&h, &s, "2");
    assert!(reply.starts_with("ERROR: [unclear_operation]"), "{reply}");
    assert!(reply.contains(&held) && reply.contains("hatch approvals show"), "{reply}");
    assert!(!reply.contains(SEPARATE_FROM_ARG), "{reply}");
    assert_eq!(q.list(None).unwrap().iter().filter(|a| a.kind == "board_set").count(), 1);
}

/// A declared operation is the model's word: with the protocol on it gets
/// an approval of its own that waits for the user, although the class
/// ran the first one unasked; with the protocol off it is ignored, and the
/// reply never mentions the marker.
#[test]
fn a_declared_operation_waits_for_the_user_and_only_with_the_protocol_on() {
    for protocol in [true, false] {
        let case = format!("protocol={protocol}");
        let (h, _, runs) = harness(recorded, cell_set);
        let s = session(&h);
        let first = turn(&h, &s, vec![vec![board("1", json!({}))]], quiet(), protocol);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "{case}");
        let done = first.approvals[0].clone();
        let again = turn(&h, &s, vec![vec![board("2", json!({SEPARATE_FROM_ARG: done}))]], quiet(), protocol);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "{case}: ran without the user");
        let reply = last_result(&h, &s, "2");
        let q = ApprovalQueue::new(&h.db);
        if protocol {
            assert_eq!(again.approvals.len(), 1, "{case}: {reply}");
            let own = q.get(&again.approvals[0]).unwrap();
            assert_ne!(own.id, done, "{case}");
            assert_eq!(own.status, ApprovalStatus::Pending, "{case}");
            assert_eq!(own.payload, json!({"cell": "A1"}), "{case}");
        } else {
            assert!(again.approvals.is_empty(), "{case}: {:?}", again.approvals);
            assert!(reply.starts_with("ERROR: [unclear_operation]"), "{case}: {reply}");
            assert!(!reply.contains(SEPARATE_FROM_ARG), "{case}: {reply}");
            assert_eq!(q.list(None).unwrap().iter().filter(|a| a.kind == "board_set").count(), 1, "{case}");
        }
    }
}

/// Each run of a recurring origin (a scheduled job) is its own operation:
/// the next run may write what the last one wrote, while a run repeating
/// its own write is refused like any other.
#[test]
fn each_run_of_a_recurring_origin_is_its_own_operation() {
    let (h, runs, _) = harness(recorded, cell_set);
    let s = session(&h);
    let run_of = |run: &str| AgentConfig {
        origin: Some(hatch_core::ids::run_origin("scheduled:ledger-daily", run)),
        ..quiet()
    };
    turn(&h, &s, vec![vec![ledger("1", json!({}), false)]], run_of("r1"), false);
    turn(&h, &s, vec![vec![ledger("1", json!({}), false)]], run_of("r2"), false);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the next run was locked out");
    turn(&h, &s, vec![vec![ledger("2", json!({}), false)]], run_of("r2"), false);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "a run repeated its own write");
    assert!(last_result(&h, &s, "2").contains("already carried out"), "{}", last_result(&h, &s, "2"));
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
fn run_plan(h: &Harness, plan: &AgentConfig) -> RunReport {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    hatch_plan::run_plan(&plan_deps(h), plan.plan_id.as_deref().unwrap(), &now()).unwrap()
}

/// The plan's step s1, as stored.
fn step_claim(h: &Harness, plan: &AgentConfig) -> hatch_policy::StepClaim {
    let scope = hatch_policy::plan_scope(plan.plan_id.as_deref().unwrap());
    StepClaims::new(&h.db).step(&scope, 1, "s1").unwrap().expect("the step is held")
}

/// The write is made in chat (ending as `ledger`), then the same
/// conversation, bound to the plan, asks for it again and is refused.
/// Returns the harness, the ledger's run count, the plan and the step
/// claim the refusal left.
fn refused_after_chat(
    ledger: fn() -> Result<ToolOutput>,
) -> (Harness, Arc<AtomicUsize>, AgentConfig, hatch_policy::StepClaim) {
    let (h, runs, _) = harness(ledger, cell_set);
    let plan = bound_plan(&h);
    let s = session(&h);
    turn(&h, &s, vec![vec![ledger_call("1")]], quiet(), false);
    turn(&h, &s, vec![vec![ledger_call("2")]], plan.clone(), false);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the refused write ran");
    let claim = step_claim(&h, &plan);
    assert_eq!(claim.status, ClaimStatus::Blocked);
    (h, runs, plan, claim)
}

fn ledger_call(id: &str) -> ToolCall {
    ledger(id, json!({}), false)
}

/// P0-1, counterexample A: the chat write took effect. The refused step
/// never gets an unknown attempt; saying it did not run does not release
/// it, a plan run does not write again, and only the user's word that the
/// chat write already covers it completes it.
#[test]
fn a_step_blocked_by_a_write_that_took_effect_is_never_released_to_write_again() {
    let (h, runs, plan, claim) = refused_after_chat(recorded);
    let open = unsettled(&h.db).unwrap();
    assert!(
        open.iter().all(|u| !u.state.contains("结果未知")),
        "the refusal left an unknown attempt: {open:?}"
    );
    let listed = open
        .iter()
        .find(|u| u.subject == claim.execution_id)
        .expect("the step waits for the user's word");
    assert!(listed.state.starts_with("未执行"), "{listed:?}");
    // The step did not run, and saying so does not release it.
    let refused = reconcile(&h.db, &claim.execution_id, None, false, "did not run", &now());
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(step_claim(&h, &plan).status, ClaimStatus::Blocked);
    for _ in 0..2 {
        let r = run_plan(&h, &plan);
        assert_eq!(r.outcome, RunOutcome::StoppedOnFailure);
        assert_eq!(runs.load(Ordering::SeqCst), 1, "a plan run wrote again");
    }
    // The user says the chat write already did what the step asks.
    reconcile(&h.db, &claim.execution_id, None, true, "covered", &now()).unwrap();
    let done = step_claim(&h, &plan);
    assert_eq!(done.status, ClaimStatus::Done);
    assert_eq!(done.blocked_by, claim.blocked_by, "the covering write is its receipt");
    let r = run_plan(&h, &plan);
    assert_eq!(r.outcome, RunOutcome::Completed, "{:?}", r.steps);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // The same word again is already settled; the opposite one is refused.
    reconcile(&h.db, &claim.execution_id, None, true, "covered", &now()).unwrap();
    assert!(reconcile(&h.db, &claim.execution_id, None, false, "x", &now()).is_err());
}

/// P0-1, counterexample B: the chat write's outcome is unknown. There is
/// one action to account for, not two: the step follows the write and is
/// never reconciled apart from it, and an account of the write that it
/// took effect leaves the step blocked, never released.
#[test]
fn a_step_blocked_by_a_write_with_an_unknown_outcome_follows_that_write() {
    let (h, runs, plan, claim) = refused_after_chat(timed_out);
    let open = unsettled(&h.db).unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    assert!(open[0].detail.contains("s1"), "the write names the step waiting on it: {open:?}");
    let write = claim.blocked_by.clone();
    // The step alone cannot be accounted for, either way.
    for applied in [false, true] {
        let r = reconcile(&h.db, &claim.execution_id, None, applied, "x", &now());
        assert!(r.is_err(), "applied={applied}: {r:?}");
    }
    run_plan(&h, &plan);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "a plan run wrote again");
    // The write took effect: the step stays blocked, the plan still does
    // not write, and saying the step did not run still releases nothing.
    reconcile(&h.db, &write, None, true, "it landed", &now()).unwrap();
    assert_eq!(step_claim(&h, &plan).status, ClaimStatus::Blocked);
    assert!(reconcile(&h.db, &claim.execution_id, None, false, "x", &now()).is_err());
    run_plan(&h, &plan);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "a plan run wrote again");
    reconcile(&h.db, &claim.execution_id, None, true, "covered", &now()).unwrap();
    assert_eq!(run_plan(&h, &plan).outcome, RunOutcome::Completed);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

/// P0-1, counterexample B the other way: the write did not take effect,
/// so the step is free and the plan carries it out, once.
#[test]
fn a_step_blocked_by_a_write_that_did_not_take_effect_runs_once() {
    let (h, runs, plan, claim) = refused_after_chat(timed_out);
    reconcile(&h.db, &claim.blocked_by, None, false, "it did not land", &now()).unwrap();
    assert!(VerificationStore::new(&h.db).open_direct(None).unwrap().is_empty());
    assert!(unsettled(&h.db).unwrap().is_empty());
    let r = run_plan(&h, &plan);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the free step did not run: {:?}", r.steps);
    run_plan(&h, &plan);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the step ran twice");
}

/// A record frozen before the marker was taken off calls still carries
/// it: it is the same action as the plain call, so a write it left with
/// an unknown outcome stays held.
#[test]
fn a_stored_marker_from_before_never_makes_a_held_write_look_new() {
    for marker in [json!(false), json!("apr_missing"), json!("")] {
        let (h, runs, _) = harness(recorded, cell_set);
        let s = session(&h);
        let owner = format!("chat:{s}");
        let legacy = json!({"entry": ENTRY, SEPARATE_FROM_ARG: marker});
        let contract = json!({"tool": "ledger_record", "arguments": legacy}).to_string();
        let store = VerificationStore::new(&h.db);
        store
            .begin_direct(
                &owner,
                "direct:effect_legacy",
                "ledger_record",
                &legacy,
                &contract,
                hatch_plan::verification::VerificationMode::Off,
                &now(),
            )
            .unwrap();
        store.outcome_unknown(&owner, "direct:effect_legacy", &now()).unwrap();
        turn(&h, &s, vec![vec![ledger_call("1")]], quiet(), false);
        assert_eq!(runs.load(Ordering::SeqCst), 0, "marker={marker}: the held write ran");
        assert!(last_result(&h, &s, "1").contains("unknown_outcome"), "marker={marker}");
    }
}

/// Replan the plan's s1 (`edit`: its new definition, if any) and approve
/// the new version, as `hatch task replan` and the user's approval do.
fn replan_s1(h: &Harness, plan: &AgentConfig, edit: Option<StepEdit>) {
    let id = plan.plan_id.as_deref().unwrap();
    let version = PlanStore::new(&h.db).get(id).unwrap().unwrap().version;
    let affected = [ReplanStep {
        step_id: "s1".into(),
        edit,
    }];
    replan_local(&h.db, id, version, &affected, "redo the entry", &now()).unwrap();
    let entry = pending_plan_approval(&h.db, id).unwrap().unwrap();
    ApprovalQueue::new(&h.db)
        .decide(&entry.id, true, "ok", &now())
        .unwrap();
    let out = execute_approved(&h.db, &h.exec, &entry.id, &now()).unwrap();
    assert!(matches!(out, ExecOutcome::Executed(_)), "{out:?}");
}

/// The plan's s1 at `version`, as stored.
fn step_claim_at(h: &Harness, plan: &AgentConfig, version: i64) -> Option<hatch_policy::StepClaim> {
    let scope = hatch_policy::plan_scope(plan.plan_id.as_deref().unwrap());
    StepClaims::new(&h.db).step(&scope, version, "s1").unwrap()
}

/// Sixteenth audit P0-1: replanning a blocked step (reset, or redefined
/// as the same action) and approving the new version proves nothing about
/// the write it waits on, whether that write's outcome is unknown or it
/// took effect. No entry carries the step out again.
#[test]
fn a_new_plan_version_never_releases_a_blocked_write() {
    let same = StepEdit {
        arguments: Some(json!({"entry": ENTRY})),
        ..Default::default()
    };
    type Ending = (&'static str, fn() -> Result<ToolOutput>);
    let endings: [Ending; 2] =
        [("unknown", timed_out), ("took effect", recorded)];
    for (ending, end) in endings {
        for (how, edit) in [("reset", None), ("same definition", Some(same.clone()))] {
            let case = format!("{ending}, {how}");
            let (h, runs, plan, claim) = refused_after_chat(end);
            replan_s1(&h, &plan, edit);
            let held = step_claim_at(&h, &plan, 2).expect("the block moved to the new version");
            assert_eq!(
                (held.status, held.execution_id.as_str()),
                (ClaimStatus::Blocked, claim.execution_id.as_str()),
                "{case}"
            );
            for _ in 0..2 {
                let r = run_plan(&h, &plan);
                assert_eq!(r.outcome, RunOutcome::StoppedOnFailure, "{case}");
                assert_eq!(runs.load(Ordering::SeqCst), 1, "{case}: a plan run wrote again");
            }
            // A chat turn bound to the new version, directly and bridged,
            // from another conversation too.
            for bridged in [false, true] {
                let s = session(&h);
                turn(&h, &s, vec![vec![ledger("3", json!({}), bridged)]], plan.clone(), false);
                assert_eq!(
                    runs.load(Ordering::SeqCst),
                    1,
                    "{case}, bridged={bridged}: a chat turn wrote again"
                );
            }
            // Saying the step did not run still releases nothing.
            assert!(reconcile(&h.db, &claim.execution_id, None, false, "x", &now()).is_err());
            run_plan(&h, &plan);
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{case}");
        }
    }
}

/// A blocked step redefined as another action in a new version is not
/// held by the write it waited on: that action runs, once, while the
/// original write still waits for its own account.
#[test]
fn a_step_redefined_as_another_action_is_not_held_by_the_block() {
    let (h, runs, plan, claim) = refused_after_chat(timed_out);
    let other = StepEdit {
        arguments: Some(json!({"entry": "Q4 open"})),
        ..Default::default()
    };
    replan_s1(&h, &plan, Some(other));
    run_plan(&h, &plan);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the other action did not run");
    run_plan(&h, &plan);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the other action ran twice");
    let original = hatch_tools::execution::execution_of_intent(&claim.blocked_by).unwrap();
    assert!(
        unsettled(&h.db).unwrap().iter().any(|u| u.subject == original),
        "the original write no longer waits for its account"
    );
}

#[test]
fn confirmation_of_an_earlier_action_cannot_complete_a_redefined_step() {
    for late in [false, true] {
        let (h, runs, plan, claim) = refused_after_chat(if late { timed_out } else { recorded });
        let other = StepEdit {
            arguments: Some(json!({"entry": "Q4 open"})),
            ..Default::default()
        };
        replan_s1(&h, &plan, Some(other));
        if late {
            let open = unsettled(&h.db).unwrap();
            assert_eq!(open.len(), 1);
            assert!(!open[0].detail.contains("s1"), "{open:?}");
            reconcile(&h.db, &claim.blocked_by, None, true, "Q3 landed", &now()).unwrap();
        }
        assert!(unsettled(&h.db).unwrap().is_empty());
        assert!(reconcile(&h.db, &claim.execution_id, None, true, "Q3 covered", &now()).is_err());
        let report = run_plan(&h, &plan);
        assert_eq!(runs.load(Ordering::SeqCst), 2, "Q4 did not run");
        if late {
            // This tool times out on every call, including the new one.
            assert_eq!(report.outcome, RunOutcome::StoppedOnFailure);
            run_plan(&h, &plan);
        } else {
            assert_eq!(report.outcome, RunOutcome::Completed);
            assert!(hatch_plan::run_plan(&plan_deps(&h), plan.plan_id.as_deref().unwrap(), &now()).is_err());
        }
        assert_eq!(runs.load(Ordering::SeqCst), 2, "Q4 ran twice");
    }
}

#[test]
fn confirmation_still_covers_a_reset_of_the_same_action() {
    let (h, runs, plan, claim) = refused_after_chat(recorded);
    replan_s1(&h, &plan, None);
    reconcile(&h.db, &claim.execution_id, None, true, "Q3 covered", &now()).unwrap();
    assert_eq!(run_plan(&h, &plan).outcome, RunOutcome::Completed);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn blocker_write_failure_preserves_the_original_across_entry_points() {
    for ending in [recorded as fn() -> Result<ToolOutput>, timed_out] {
        let (h, runs, _) = harness(ending, cell_set);
        let plan = bound_plan(&h);
        let s = session(&h);
        turn(&h, &s, vec![vec![ledger_call("1")]], quiet(), false);
        h.db.conn().execute_batch(
            "CREATE TRIGGER break_block BEFORE UPDATE OF status ON step_claims
             BEGIN SELECT RAISE(ABORT,'block failed'); END;
             CREATE TRIGGER no_placeholder BEFORE INSERT ON step_claims
             WHEN NEW.status!='blocked' OR NEW.blocked_by=''
             BEGIN SELECT RAISE(ABORT,'incomplete blocker'); END;",
        ).unwrap();
        // Even with the former transition unavailable, the first and
        // only insert must already carry the complete blocker.
        turn(&h, &s, vec![vec![ledger_call("2")]], plan.clone(), false);
        let claim = step_claim(&h, &plan);
        assert_eq!(claim.status, ClaimStatus::Blocked);
        assert!(!claim.blocked_by.is_empty());
        assert!(StepClaims::new(&h.db).unsettled().unwrap().is_empty());
        assert!(!StepClaims::new(&h.db).interrupted(&claim.execution_id, &now()).unwrap());
        h.db.conn().execute_batch("DROP TRIGGER break_block; DROP TRIGGER no_placeholder").unwrap();
        run_plan(&h, &plan);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        turn(&h, &s, vec![vec![ledger_call("3")]], plan.clone(), false);
        assert_eq!(step_claim(&h, &plan).status, ClaimStatus::Blocked);
        run_plan(&h, &plan);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn damaged_contract_is_visible_but_never_authorizes_coverage_or_replay() {
    for ending in [recorded as fn() -> Result<ToolOutput>, timed_out] {
        let (h, runs, plan, claim) = refused_after_chat(ending);
        assert_eq!(h.db.conn().execute(
            "UPDATE verification_runs SET contract='{' WHERE version=0 AND step_id=?1",
            [&claim.blocked_by],
        ).unwrap(), 1);
        let open = unsettled(&h.db).unwrap();
        assert!(open.iter().any(|r| r.subject == claim.execution_id
            && r.state.contains("损坏") && r.detail.contains(&claim.blocked_by)), "{open:?}");
        for applied in [true, false] {
            assert!(reconcile(&h.db, &claim.execution_id, None, applied, "x", &now()).is_err());
        }
        run_plan(&h, &plan);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(step_claim(&h, &plan).status, ClaimStatus::Blocked);
    }
}

#[test]
fn replay_of_a_reported_error_never_counts_as_done() {
    let (h, _, runs) = harness(recorded, || Ok(r#"{"isError":true,"message":"partial"}"#.into()));
    let s = session(&h);
    // A second call cannot turn the original error into a successful receipt.
    let report = turn(&h, &s, vec![vec![board("1", json!({}))],
        vec![board("2", json!({SEPARATE_FROM_ARG: ""}))]], quiet(), false);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let reply = last_result(&h, &s, "2");
    assert!(reply.contains("可能已部分生效"), "{reply}");
    assert!(last_result(&h, &s, "1").contains("可能已部分生效"));
    assert_eq!(report.calls.len(), 2);
    assert!(report.calls.iter().all(|c| c.stage == hatch_agent::reanchor::CallStage::Unsettled));
}

#[test]
fn claim_digest_preserves_array_order_and_ignores_object_order_and_marker() {
    use hatch_plan::verification::{arguments_digest, digest};
    let marked = json!({"z":[{"b":1,"a":2},3],"a":true,SEPARATE_FROM_ARG:"apr_old"});
    let expected = digest(br#"{"a":true,"z":[{"a":2,"b":1},3]}"#);
    assert_eq!(arguments_digest(&marked), expected);
    assert_ne!(arguments_digest(&json!({"a":true,"z":[3,{"a":2,"b":1}]})), expected);
}

#[test]
fn a_run_marker_without_a_scheduler_binding_never_joins_two_turns() {
    const ORIGIN: &str = "scheduled:daily#run:jrun_1234";
    let config = AgentConfig { origin: Some(ORIGIN.into()), ..quiet() };
    // Nothing tells whom the run acts for: it does not write unasked.
    let (h, _, runs) = harness(recorded, cell_set);
    turn(&h, &session(&h), vec![vec![board("1", json!({}))]], config.clone(), false);
    assert_eq!(runs.load(Ordering::SeqCst), 0);

    let (h, _, runs) = harness(recorded, cell_set);
    let s = session(&h);
    hatch_store::lineage::record(&h.db.conn(), ORIGIN, "job:job_1", &now()).unwrap();
    turn(&h, &s, vec![vec![board("1", json!({}))]], config.clone(), false);
    turn(&h, &s, vec![vec![board("2", json!({}))]], config, false);
    assert!(last_result(&h, &s, "2").contains("unclear_operation"));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_failed_claim_insert_rolls_back_the_direct_intent_before_any_effect() {
    let (h, runs, _) = harness(recorded, cell_set);
    let plan = bound_plan(&h);
    let s = session(&h);
    h.db.conn().execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON step_claims
         BEGIN SELECT RAISE(ABORT,'claim failed'); END;",
    ).unwrap();
    let err = try_turn(&h, &s, vec![vec![ledger_call("1")]], plan.clone(), false).err().unwrap();
    assert!(err.to_string().contains("claim failed"), "{err}");
    assert!(step_claim_at(&h, &plan, 1).is_none());
    assert!(VerificationStore::new(&h.db).open_direct(None).unwrap().is_empty());
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    h.db.conn().execute_batch("DROP TRIGGER fail_insert").unwrap();
    run_plan(&h, &plan);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}
