//! Explicit revision of a pending proposal (T09), end to end through the
//! agent loop and the trusted runtime's revision entry. The tool is a
//! stand-in with no mail or calendar meaning: an inventory reservation
//! through a connector.
//!
//! The user asks to reserve 200 units (A), then to make that 150 and to
//! reserve another 200 separately (B). A is revised, never duplicated and
//! never run on the way; B is a separate operation and stays as it is.
//! The old version of A can never run, and approving the new one runs
//! exactly one reservation of 150.
//!
//! Also the review counterexamples: another operation of the same kind
//! and class, a damaged stored payload, a replay from another turn, and
//! the original call repeated after the revision.

use hatch_agent::{Agent, AgentConfig, SessionStore, TurnReport};
use hatch_core::time::now;
use hatch_core::{CancelToken, Result};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Router, ToolCall};
use hatch_plan::{pending_plan_approval, PlanApproveExecutor, PlanStep, PlanStore, RiskLevel, StepStatus};
use hatch_policy::{ApprovalQueue, ApprovalStatus, Revised, RevisionRefusal};
use hatch_test_support::agent::{call, Harness};
use hatch_office::office_registry;
use hatch_tools::operation::SEPARATE_FROM_ARG;
use hatch_tools::verification::CORRECTS_APPROVAL_ARG;
use hatch_tools::{
    execute_approved, revise_pending, ActionExecutor, ConnectorTool, ExecContext, ExecOutcome,
    ExecutorRegistry, RevisionCall, ToolContext, REVISION_REASON,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

// The verification mode and the separate-operation switch are read from
// the environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

const RESERVE: &str = "connector_stock_reserve";

/// Records the arguments of every reservation actually carried out.
/// Identifies its target as the connector executor does.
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
        .with(Arc::new(Recording(done.clone())));
    (h, done)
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

/// The trusted context of the turn that proposed `approval_id`: the scope
/// the runtime would pass when that turn revises its own proposal.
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
        call_id: "revise".into(),
        cancel: CancelToken::new(),
        intent_review: None,
    }
}

fn revise(h: &Harness, ctx: &ToolContext, id: &str, version: i64, request: &str, qty: i64) -> Revised {
    revise_with(h, ctx, id, version, request, RESERVE, qty)
}

fn revise_with(
    h: &Harness,
    ctx: &ToolContext,
    id: &str,
    version: i64,
    request: &str,
    tool: &str,
    qty: i64,
) -> Revised {
    let arguments = json!({"qty": qty});
    revise_pending(
        &h.tools,
        &h.exec,
        &h.gate,
        ctx,
        &RevisionCall {
            approval_id: id,
            expected_version: version,
            request_id: request,
            tool,
            arguments: &arguments,
        },
    )
    .unwrap()
}

fn reservations(h: &Harness) -> Vec<hatch_policy::Approval> {
    ApprovalQueue::new(&h.db)
        .list(None)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == "connector_call")
        .collect()
}

/// A reserves 200 and B, declared separate, reserves 200: two pending
/// approvals of two operations.
fn two_reservations(h: &Harness) -> (String, String, String) {
    let s = SessionStore::new(&h.db).create("t", &now()).unwrap();
    let first = turn(h, &s, vec![call("a", RESERVE, json!({"qty": 200}))], unbound());
    assert_eq!(first.approvals.len(), 1);
    let a = first.approvals[0].clone();
    let second = turn(
        h,
        &s,
        vec![call("b", RESERVE, json!({"qty": 200, SEPARATE_FROM_ARG: a}))],
        unbound(),
    );
    assert_eq!(second.approvals.len(), 1);
    let b = second.approvals[0].clone();
    assert_ne!(a, b);
    (s, a, b)
}

#[test]
fn a_revised_reservation_replaces_its_own_version_and_leaves_the_separate_one() {
    let (h, done) = harness();
    let (_, a, b) = two_reservations(&h);
    let q = ApprovalQueue::new(&h.db);
    let ctx = scope_of(&h, &a);

    let Revised::Created { id: a2, operation, version } = revise(&h, &ctx, &a, 1, "r1", 150) else {
        panic!("A is revised");
    };
    assert_eq!((operation.as_str(), version), (a.as_str(), 2));
    assert!(done.lock().unwrap().is_empty(), "revising writes nothing outside");

    // A: only the new version waits, and it asks the user again.
    let old = q.get(&a).unwrap();
    assert_eq!(old.status, ApprovalStatus::Invalidated);
    assert_eq!(old.superseded_by(), Some(a2.as_str()));
    let new = q.get(&a2).unwrap();
    assert_eq!(new.status, ApprovalStatus::Pending);
    assert_eq!(new.payload["arguments"], json!({"qty": 150}));
    assert!(new.reasons.iter().any(|r| r == REVISION_REASON), "{:?}", new.reasons);
    // B: unchanged, still its own operation.
    let separate = q.get(&b).unwrap();
    assert_eq!(separate.status, ApprovalStatus::Pending);
    assert_eq!(separate.payload["arguments"], json!({"qty": 200}));
    assert_eq!(q.version_of(&b).unwrap().version, 1);
    let pending: Vec<_> = reservations(&h)
        .into_iter()
        .filter(|r| r.status == ApprovalStatus::Pending)
        .map(|r| r.id)
        .collect();
    assert_eq!(pending.len(), 2, "{pending:?}");
    assert!(pending.contains(&a2) && pending.contains(&b));

    // Retrying the same request creates nothing more.
    assert_eq!(
        revise(&h, &ctx, &a, 1, "r1", 150),
        Revised::Replayed { id: a2.clone(), operation: a.clone(), version: 2 }
    );
    // Another request against the replaced version is stale.
    assert_eq!(revise(&h, &ctx, &a, 1, "r2", 120), Revised::Refused(RevisionRefusal::Stale { latest: 2 }));
    assert_eq!(reservations(&h).len(), 3);

    // The old version can never run.
    let t = now();
    assert!(q.decide(&a, true, "ok", &t).is_err());
    let replay = execute_approved(&h.db, &h.exec, &a, &t);
    assert!(!matches!(replay, Ok(ExecOutcome::Executed(_))), "{replay:?}");
    assert!(done.lock().unwrap().is_empty());

    // Approving the new version runs one reservation of 150; B is decided
    // on its own.
    q.decide(&a2, true, "ok", &t).unwrap();
    let ran = execute_approved(&h.db, &h.exec, &a2, &t).unwrap();
    assert!(matches!(ran, ExecOutcome::Executed(_)), "{ran:?}");
    let again = execute_approved(&h.db, &h.exec, &a2, &t);
    assert!(!matches!(again, Ok(ExecOutcome::Executed(_))), "{again:?}");
    assert_eq!(*done.lock().unwrap(), vec![json!({"qty": 150})]);
    q.decide(&b, false, "no", &t).unwrap();
    assert_eq!(q.get(&b).unwrap().status, ApprovalStatus::Rejected);
    assert_eq!(q.get(&a2).unwrap().status, ApprovalStatus::Executed);

    // What ran cannot be revised away.
    assert_eq!(
        revise(&h, &ctx, &a2, 2, "r3", 100),
        Revised::Refused(RevisionRefusal::NotPending(ApprovalStatus::Executed))
    );
    assert_eq!(done.lock().unwrap().len(), 1);
}

#[test]
fn repeating_the_revised_action_in_its_turn_finds_the_revised_version() {
    let (h, done) = harness();
    let (_, a, _) = two_reservations(&h);
    let ctx = scope_of(&h, &a);
    let Revised::Created { id: a2, .. } = revise(&h, &ctx, &a, 1, "r1", 150) else {
        panic!("A is revised");
    };
    // The same call the revision made, dispatched plainly in the same
    // turn: the revised version holds it, no third approval is queued.
    let repeat = hatch_tools::dispatch_call(
        &h.tools,
        &h.exec,
        &h.gate,
        &call("repeat", RESERVE, json!({"qty": 150})),
        &ctx,
    );
    assert_eq!(repeat.approval_id.as_deref(), Some(a2.as_str()), "{}", repeat.content);
    assert_eq!(reservations(&h).len(), 3);
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn a_revision_outside_its_scope_changes_nothing() {
    let (h, done) = harness();
    let (_, a, b) = two_reservations(&h);
    let q = ApprovalQueue::new(&h.db);
    let before = reservations(&h).len();
    let unchanged = |why: Revised| {
        assert!(matches!(why, Revised::Refused(_)), "{why:?}");
        assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Pending);
        assert_eq!(q.get(&b).unwrap().status, ApprovalStatus::Pending);
        assert_eq!(reservations(&h).len(), before);
    };

    // Another conversation cannot reach it, nor learn it exists.
    let mut stranger = scope_of(&h, &a);
    stranger.origin = "chat:someone-else".into();
    let r = revise(&h, &stranger, &a, 1, "r1", 150);
    assert_eq!(r, Revised::Refused(RevisionRefusal::Unknown));
    unchanged(r);
    // The turn that proposed B cannot revise A.
    let r = revise(&h, &scope_of(&h, &b), &a, 1, "r2", 150);
    assert_eq!(r, Revised::Refused(RevisionRefusal::OtherTurn));
    unchanged(r);
    // A version that was never current, or a forged id.
    let ctx = scope_of(&h, &a);
    let r = revise(&h, &ctx, &a, 2, "r3", 150);
    assert_eq!(r, Revised::Refused(RevisionRefusal::Stale { latest: 1 }));
    unchanged(r);
    let r = revise(&h, &ctx, "apr_forged", 1, "r4", 150);
    assert_eq!(r, Revised::Refused(RevisionRefusal::Unknown));
    unchanged(r);
    // The same proposal again is no revision.
    let r = revise(&h, &ctx, &a, 1, "r5", 200);
    assert_eq!(r, Revised::Refused(RevisionRefusal::Unchanged));
    unchanged(r);
    // An operation marker or a correction cannot ride along.
    for extra in [json!({"qty": 150, SEPARATE_FROM_ARG: b}), json!({"qty": 150, CORRECTS_APPROVAL_ARG: b})] {
        let r = revise_pending(
            &h.tools,
            &h.exec,
            &h.gate,
            &ctx,
            &RevisionCall {
                approval_id: &a,
                expected_version: 1,
                request_id: "r6",
                tool: RESERVE,
                arguments: &extra,
            },
        )
        .unwrap();
        assert!(matches!(r, Revised::Refused(RevisionRefusal::NotRevisable(_))), "{extra}: {r:?}");
        unchanged(r);
    }
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn a_proposal_bound_to_a_plan_step_is_not_revised_in_place() {
    let (h, done) = harness();
    let t = now();
    let plan = PlanStore::new(&h.db)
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
    let out = execute_approved(&h.db, &h.exec, &entry.id, &t).unwrap();
    assert!(matches!(out, ExecOutcome::Executed(_)), "{out:?}");
    let config = AgentConfig {
        plan_id: Some(plan.id),
        ..unbound()
    };
    let s = SessionStore::new(&h.db).create("t", &t).unwrap();
    let r = turn(&h, &s, vec![call("one", RESERVE, json!({"qty": 200}))], config);
    assert_eq!(r.approvals.len(), 1);
    let held = r.approvals[0].clone();

    let ctx = scope_of(&h, &held);
    assert_eq!(revise(&h, &ctx, &held, 1, "r1", 150), Revised::Refused(RevisionRefusal::Bound));
    assert_eq!(ApprovalQueue::new(&h.db).get(&held).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(reservations(&h).len(), 1);
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn another_operation_of_the_same_kind_and_class_is_no_revision() {
    let (mut h, done) = harness();
    h.tools = h.tools.with(Arc::new(ConnectorTool {
        connector: "stock".into(),
        op: "discard".into(),
        description: "Discard units of stock".into(),
        parameters: json!({"type": "object", "properties": {"qty": {"type": "integer"}}}),
        read_only: false,
    }));
    let (_, a, _) = two_reservations(&h);
    let q = ApprovalQueue::new(&h.db);
    let before = reservations(&h).len();
    let ctx = scope_of(&h, &a);
    // Discarding 150 is not reserving 150, though both are connector
    // calls of one class.
    assert_eq!(
        revise_with(&h, &ctx, &a, 1, "discard", "connector_stock_discard", 150),
        Revised::Refused(RevisionRefusal::DifferentAction)
    );
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(q.successor_of(&a).unwrap(), None);
    assert_eq!(reservations(&h).len(), before);
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn a_damaged_proposal_is_kept_as_it_is() {
    let (h, done) = harness();
    let (_, a, _) = two_reservations(&h);
    let q = ApprovalQueue::new(&h.db);
    h.db.conn()
        .execute("UPDATE approvals SET payload = '{}' WHERE id = ?1", [&a])
        .unwrap();
    assert!(!q.get(&a).unwrap().payload_intact());
    let before = reservations(&h).len();
    let ctx = scope_of(&h, &a);
    assert_eq!(revise(&h, &ctx, &a, 1, "r1", 150), Revised::Refused(RevisionRefusal::Damaged));
    let kept = q.get(&a).unwrap();
    assert_eq!((kept.status, kept.payload.clone()), (ApprovalStatus::Pending, json!({})));
    assert_eq!(q.successor_of(&a).unwrap(), None);
    assert_eq!(reservations(&h).len(), before);
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn a_replayed_revision_is_answered_only_in_its_own_turn() {
    let (h, _) = harness();
    let (_, a, _) = two_reservations(&h);
    let mut ctx = scope_of(&h, &a);
    let Revised::Created { id: a2, .. } = revise(&h, &ctx, &a, 1, "r1", 150) else {
        panic!("A is revised");
    };
    ctx.turn_id = "another-turn".into();
    assert_eq!(revise(&h, &ctx, &a, 1, "r1", 150), Revised::Refused(RevisionRefusal::OtherTurn));
    ctx.origin = "chat:someone-else".into();
    assert_eq!(revise(&h, &ctx, &a, 1, "r1", 150), Revised::Refused(RevisionRefusal::Unknown));
    let q = ApprovalQueue::new(&h.db);
    assert_eq!(q.successor_of(&a).unwrap(), Some(a2.clone()));
    assert_eq!(q.successor_of(&a2).unwrap(), None);
    assert_eq!(reservations(&h).len(), 3);
}

#[test]
fn the_original_call_repeated_after_a_revision_is_not_proposed_again() {
    let (h, done) = harness();
    let (_, a, _) = two_reservations(&h);
    let q = ApprovalQueue::new(&h.db);
    let mut ctx = scope_of(&h, &a);
    ctx.call_id = "a".into();
    let Revised::Created { id: a2, .. } = revise(&h, &ctx, &a, 1, "r1", 150) else {
        panic!("A is revised");
    };
    let count = reservations(&h).len();
    let pending = || {
        reservations(&h)
            .into_iter()
            .filter(|r| r.status == ApprovalStatus::Pending)
            .count()
    };
    assert_eq!(pending(), 2);

    // The original call again, in its own turn and in a later one: the
    // old version stays void and the call is told which version holds
    // the operation now.
    for turn_id in [ctx.turn_id.clone(), "later-turn".to_string()] {
        let mut again = scope_of(&h, &a);
        again.call_id = "a".into();
        again.turn_id = turn_id.clone();
        let repeat = hatch_tools::dispatch_call(
            &h.tools,
            &h.exec,
            &h.gate,
            &call("a", RESERVE, json!({"qty": 200})),
            &again,
        );
        assert!(repeat.content.starts_with("ERROR: [revised_operation]"), "{turn_id}: {}", repeat.content);
        assert!(repeat.content.contains(&a2), "{turn_id}: {}", repeat.content);
        assert_eq!(repeat.approval_id, None, "{turn_id}");
        assert_eq!(reservations(&h).len(), count, "{turn_id}");
        assert_eq!(pending(), 2, "{turn_id}");
        assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Invalidated);
    }

    // Declared as a separate operation, the old content is proposed anew,
    // and still waits for the user.
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var(hatch_tools::operation::SEPARATE_OPERATIONS_ENV, "1");
    let separate = hatch_tools::dispatch_call(
        &h.tools,
        &h.exec,
        &h.gate,
        &call("c", RESERVE, json!({"qty": 200, SEPARATE_FROM_ARG: a})),
        &ctx,
    );
    let own = separate.approval_id.clone().expect(&separate.content);
    assert!(own != a && own != a2, "{own}");
    assert_eq!(q.get(&own).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(pending(), 3);
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn arguments_outside_the_tool_schema_never_replace_a_proposal() {
    let (h, done) = harness();
    let (_, a, _) = two_reservations(&h);
    let q = ApprovalQueue::new(&h.db);
    let before = reservations(&h).len();
    let ctx = scope_of(&h, &a);
    for bad in [
        json!({"qty": "oops"}),
        json!({"qty": 1.5}),
        json!({"qty": -1}),
        json!({"qty": 0}),
        json!(["qty", 150]),
    ] {
        let r = revise_pending(
            &h.tools,
            &h.exec,
            &h.gate,
            &ctx,
            &RevisionCall {
                approval_id: &a,
                expected_version: 1,
                request_id: "bad",
                tool: RESERVE,
                arguments: &bad,
            },
        )
        .unwrap();
        assert!(matches!(r, Revised::Refused(RevisionRefusal::InvalidArguments(_))), "{bad}: {r:?}");
        assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Pending, "{bad}");
        assert_eq!(q.successor_of(&a).unwrap(), None, "{bad}");
        assert_eq!(reservations(&h).len(), before, "{bad}");
    }
    // The refused request id stays free for a valid revision.
    assert!(matches!(revise(&h, &ctx, &a, 1, "bad", 150), Revised::Created { .. }));
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn no_revision_proposes_an_action_whose_attempt_is_unsettled() {
    let (h, done) = harness();
    let (_, a, _) = two_reservations(&h);
    let q = ApprovalQueue::new(&h.db);
    // Another conversation proposed reserving 150; it is approved and
    // has not finished, so nobody knows yet whether it took effect.
    let s = SessionStore::new(&h.db).create("other", &now()).unwrap();
    let other = turn(&h, &s, vec![call("other", RESERVE, json!({"qty": 150}))], unbound());
    assert_eq!(other.approvals.len(), 1);
    let busy = other.approvals[0].clone();
    q.decide(&busy, true, "ok", &now()).unwrap();
    let before = reservations(&h).len();

    let ctx = scope_of(&h, &a);
    assert_eq!(revise(&h, &ctx, &a, 1, "r1", 150), Revised::Refused(RevisionRefusal::Unsettled));
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(q.successor_of(&a).unwrap(), None);
    assert_eq!(q.get(&busy).unwrap().status, ApprovalStatus::Approved);
    assert_eq!(reservations(&h).len(), before);
    // Another quantity is another action: that revision goes ahead.
    assert!(matches!(revise(&h, &ctx, &a, 1, "r2", 120), Revised::Created { .. }));
    assert!(done.lock().unwrap().is_empty());
}

#[test]
fn a_tool_whose_schema_cannot_be_checked_has_no_revisions() {
    let (mut h, done) = harness();
    h.tools = h.tools.with(Arc::new(ConnectorTool {
        connector: "stock".into(),
        op: "hold".into(),
        description: "Hold units of stock".into(),
        parameters: json!({
            "type": "object",
            "properties": {"qty": {"oneOf": [{"type": "integer", "minimum": 1}, {"type": "string"}]}}
        }),
        read_only: false,
    }));
    let s = SessionStore::new(&h.db).create("t", &now()).unwrap();
    let first = turn(&h, &s, vec![call("h", "connector_stock_hold", json!({"qty": 200}))], unbound());
    assert_eq!(first.approvals.len(), 1);
    let held = first.approvals[0].clone();
    let before = reservations(&h).len();
    let ctx = scope_of(&h, &held);
    let r = revise_with(&h, &ctx, &held, 1, "r1", "connector_stock_hold", 150);
    assert!(matches!(r, Revised::Refused(RevisionRefusal::NotRevisable(_))), "{r:?}");
    let q = ApprovalQueue::new(&h.db);
    assert_eq!(q.get(&held).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(q.successor_of(&held).unwrap(), None);
    assert_eq!(reservations(&h).len(), before);
    assert!(done.lock().unwrap().is_empty());
}

/// A pending hold of 200 through a tool whose quantity is declared by
/// `qty`, and the trusted scope of its turn.
fn held_with(qty: Value) -> (Harness, Arc<Mutex<Vec<Value>>>, String) {
    let (mut h, done) = harness();
    h.tools = h.tools.with(Arc::new(ConnectorTool {
        connector: "stock".into(),
        op: "hold".into(),
        description: "Hold units of stock".into(),
        parameters: json!({"type": "object", "properties": {"qty": qty}}),
        read_only: false,
    }));
    let s = SessionStore::new(&h.db).create("t", &now()).unwrap();
    let first = turn(&h, &s, vec![call("h", "connector_stock_hold", json!({"qty": 200}))], unbound());
    assert_eq!(first.approvals.len(), 1);
    let held = first.approvals[0].clone();
    (h, done, held)
}

#[test]
fn bounds_are_never_passed_by_rounding() {
    for (qty_schema, bad) in [
        (json!({"type": "integer", "maximum": 9007199254740992_u64}), json!({"qty": 9007199254740993_u64})),
        (json!({"type": "number", "multipleOf": 1}), json!({"qty": 1.0000000005})),
    ] {
        let (h, done, held) = held_with(qty_schema.clone());
        let ctx = scope_of(&h, &held);
        let r = revise_pending(
            &h.tools,
            &h.exec,
            &h.gate,
            &ctx,
            &RevisionCall {
                approval_id: &held,
                expected_version: 1,
                request_id: "r1",
                tool: "connector_stock_hold",
                arguments: &bad,
            },
        )
        .unwrap();
        assert!(matches!(r, Revised::Refused(RevisionRefusal::InvalidArguments(_))), "{qty_schema} {bad}: {r:?}");
        let q = ApprovalQueue::new(&h.db);
        assert_eq!(q.get(&held).unwrap().status, ApprovalStatus::Pending, "{bad}");
        assert_eq!(q.successor_of(&held).unwrap(), None, "{bad}");
        assert!(done.lock().unwrap().is_empty());
    }
}
