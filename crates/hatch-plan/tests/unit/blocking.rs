use super::*;
use crate::plan::{PlanStep, RiskLevel, StepStatus};
use hatch_core::time::now;
use hatch_store::Db;
use serde_json::json;
use std::sync::Arc;

fn step(id: &str) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: "t".into(),
        tool: "memory_search".into(),
        arguments: json!({"query": "x"}),
        files: vec![],
        expected: "ok".into(),
        risk: RiskLevel::Low,
        status: StepStatus::Pending,
        output: String::new(),
        approval_id: None,
    }
}

/// Approve the way the product does: decide the plan's pending queue
/// entry, then execute the decision (the executor applies it).
fn approve_via_queue(db: &Db, plan_id: &str, now: &Timestamp) -> Plan {
    let entry = crate::pending_plan_approval(db, plan_id)
        .unwrap()
        .unwrap();
    hatch_policy::ApprovalQueue::new(db)
        .decide(&entry.id, true, "ok", now)
        .unwrap();
    let exec = hatch_tools::ExecutorRegistry::new().with(Arc::new(
        crate::PlanApproveExecutor::new("test"),
    ));
    hatch_tools::execute_approved(db, &exec, &entry.id, now).unwrap();
    PlanStore::new(db).get(plan_id).unwrap().unwrap()
}

fn executing_plan(db: &Db, now: &Timestamp) -> Plan {
    let store = PlanStore::new(db);
    let plan = store
        .create("做 X", "", "m", vec![step("s1"), step("s2")], false, now)
        .unwrap();
    let plan = approve_via_queue(db, &plan.id, now);
    assert_eq!(plan.status, PlanStatus::Approved);
    store.set_running(&plan.id, true, now).unwrap();
    store.get(&plan.id).unwrap().unwrap()
}

#[test]
fn block_unblock_roundtrip_and_cancel_from_blocked() {
    let db = Db::open_in_memory().unwrap();
    let store = PlanStore::new(&db);
    let now = now();
    let plan = executing_plan(&db, &now);
    assert_eq!(plan.status, PlanStatus::Executing);

    let plan = store.block(&plan.id, "cli", "等用户确认", &now).unwrap();
    assert_eq!(plan.status, PlanStatus::Blocked);
    assert_eq!(plan.decision_note, "等用户确认");
    assert!(!plan.status.is_terminal());

    // Blocking twice is an error.
    assert!(store.block(&plan.id, "cli", "再等", &now).is_err());

    let plan = store.unblock(&plan.id, &now).unwrap();
    assert_eq!(plan.status, PlanStatus::Executing);

    // Block again, then cancel from blocked is allowed.
    let plan = store.block(&plan.id, "cli", "等外部依赖", &now).unwrap();
    let plan = store.cancel(&plan.id, "cli", "不等了", &now).unwrap();
    assert_eq!(plan.status, PlanStatus::Cancelled);
    assert!(plan.status.is_terminal());
}

#[test]
fn block_illegal_states() {
    let db = Db::open_in_memory().unwrap();
    let store = PlanStore::new(&db);
    let now = now();

    // Draft cannot block: nothing is running.
    let draft = store
        .create("做 X", "", "m", vec![step("s1")], true, &now)
        .unwrap();
    assert!(store.block(&draft.id, "cli", "等", &now).is_err());

    // Approved-but-not-running cannot block either.
    let plan = store
        .create("做 Y", "", "m", vec![step("s1")], false, &now)
        .unwrap();
    let plan = approve_via_queue(&db, &plan.id, &now);
    assert_eq!(plan.status, PlanStatus::Approved);
    assert!(store.block(&plan.id, "cli", "等", &now).is_err());

    // Terminal plans cannot block.
    let plan = executing_plan(&db, &now);
    store.mark_completed(&plan.id, &now).unwrap();
    assert!(store.block(&plan.id, "cli", "等", &now).is_err());

    // Unblocking a plan that never blocked is an error.
    let plan = executing_plan(&db, &now);
    assert!(store.unblock(&plan.id, &now).is_err());
}

#[test]
fn fail_from_executing_and_blocked() {
    let db = Db::open_in_memory().unwrap();
    let store = PlanStore::new(&db);
    let now = now();

    let plan = executing_plan(&db, &now);
    let plan = store.fail(&plan.id, "cli", "工具连环报错", &now).unwrap();
    assert_eq!(plan.status, PlanStatus::Failed);
    assert!(plan.status.is_terminal());
    assert_eq!(plan.decision_note, "工具连环报错");

    // Blocked can fail too (the thing it waited on died).
    let plan = executing_plan(&db, &now);
    let plan = store.block(&plan.id, "cli", "等外部服务", &now).unwrap();
    let plan = store.fail(&plan.id, "cli", "外部服务挂了", &now).unwrap();
    assert_eq!(plan.status, PlanStatus::Failed);

    // A failed plan cannot fail, block, or be cancelled again.
    assert!(store.fail(&plan.id, "cli", "再败", &now).is_err());
    assert!(store.block(&plan.id, "cli", "等", &now).is_err());
    assert!(store.cancel(&plan.id, "cli", "取消", &now).is_err());
}

#[test]
fn fail_illegal_states() {
    let db = Db::open_in_memory().unwrap();
    let store = PlanStore::new(&db);
    let now = now();

    let draft = store
        .create("做 X", "", "m", vec![step("s1")], true, &now)
        .unwrap();
    assert!(store.fail(&draft.id, "cli", "败", &now).is_err());

    let plan = store
        .create("做 Y", "", "m", vec![step("s1")], false, &now)
        .unwrap();
    let plan = approve_via_queue(&db, &plan.id, &now);
    assert!(store.fail(&plan.id, "cli", "败", &now).is_err());
}

#[test]
fn current_step_set_clear_and_unknown_rejected() {
    let db = Db::open_in_memory().unwrap();
    let store = PlanStore::new(&db);
    let now = now();
    let plan = executing_plan(&db, &now);
    assert_eq!(plan.current_step, None);

    let plan = store.set_current_step(&plan.id, Some("s2"), &now).unwrap();
    assert_eq!(plan.current_step.as_deref(), Some("s2"));

    // Unknown step id is an error, never a silent dangle.
    assert!(store
        .set_current_step(&plan.id, Some("s9"), &now)
        .is_err());
    let plan = store.get(&plan.id).unwrap().unwrap();
    assert_eq!(plan.current_step.as_deref(), Some("s2"));

    let plan = store.set_current_step(&plan.id, None, &now).unwrap();
    assert_eq!(plan.current_step, None);
}

#[test]
fn completing_clears_current_step() {
    let db = Db::open_in_memory().unwrap();
    let store = PlanStore::new(&db);
    let now = now();
    let plan = executing_plan(&db, &now);
    store.set_current_step(&plan.id, Some("s1"), &now).unwrap();
    store.mark_completed(&plan.id, &now).unwrap();
    let plan = store.get(&plan.id).unwrap().unwrap();
    assert_eq!(plan.status, PlanStatus::Completed);
    assert_eq!(plan.current_step, None);
}
