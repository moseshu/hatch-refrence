use super::*;
use crate::{latest_plan_approval, Plan, PlanApproveExecutor, PlanStep, PlanStore, RiskLevel, StepStatus};
use hatch_core::time::parse_rfc3339;
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_tools::{execute_approved, ExecutorRegistry};
use std::sync::Arc;

fn now() -> Timestamp {
    parse_rfc3339("2026-11-12T00:00:00Z").unwrap()
}

fn approved_plan(db: &Db) -> Plan {
    let step = PlanStep {
        id: "s1".into(),
        title: "step s1".into(),
        tool: "stub_echo".into(),
        arguments: serde_json::json!({}),
        files: vec![],
        expected: "stub output".into(),
        risk: RiskLevel::Low,
        status: StepStatus::Pending,
        output: String::new(),
        approval_id: None,
    };
    let plan = PlanStore::new(db)
        .create("test task", "", "", vec![step], false, &now())
        .unwrap();
    let entry = latest_plan_approval(db, &plan).unwrap().expect("plan approval");
    let q = ApprovalQueue::new(db);
    let status = q.decide(&entry.id, true, "test approve plan", &now()).unwrap();
    assert_eq!(status, ApprovalStatus::Approved);
    let exec = ExecutorRegistry::new().with(Arc::new(PlanApproveExecutor::new("test")));
    execute_approved(db, &exec, &entry.id, &now()).unwrap();
    PlanStore::new(db).get(&plan.id).unwrap().unwrap()
}

fn insert_task(db: &Db, plan_id: &str, owner: &str, generation: i64) {
    db.conn()
        .execute(
            "INSERT INTO tasks(id,kind,title,owner,status,last_heartbeat,created_at,updated_at,plan_id,lease_owner,lease_generation)
                 VALUES('task-1','plan','t','user','running','2026-11-12T00:00:00Z','2026-11-12T00:00:00Z','2026-11-12T00:00:00Z',?1,?2,?3)",
            params![plan_id, owner, generation],
        )
        .unwrap();
}

fn executed<'a>(plan: &'a Plan, output: &'a str, now: &'a Timestamp) -> Executed<'a> {
    Executed {
        owner: &plan.id,
        version: plan.version as i64,
        step: "s1",
        output,
        receipt: "",
        approval: "",
        now,
    }
}

#[test]
fn stale_lease_cannot_land_verification_writes() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = Db::open(&dir.path().join("hatch.db")).unwrap();
    let plan = approved_plan(&db);
    insert_task(&db, &plan.id, "worker-1", 1);
    let version = plan.version as i64;
    let contract = crate::verification::contract(&plan, &plan.steps[0]).unwrap();

    let store = VerificationStore::with_fence(
        &db,
        Some(LeaseFence { owner: "worker-1".into(), generation: 1 }),
    );
    assert!(store
        .begin(&plan.id, version, "s1", &contract, VerificationMode::Observe, &now())
        .unwrap());

    // Takeover: another worker now holds the task at generation 2.
    db.conn()
        .execute(
            "UPDATE tasks SET lease_owner='worker-2', lease_generation=2 WHERE id='task-1'",
            [],
        )
        .unwrap();

    let err = store
        .executed(&executed(&plan, "late output", &now()))
        .expect_err("stale lease write must be rejected");
    assert!(err.to_string().contains("租约"), "{err}");

    // The current lease holder can write.
    let store2 = VerificationStore::with_fence(
        &db,
        Some(LeaseFence { owner: "worker-2".into(), generation: 2 }),
    );
    store2.executed(&executed(&plan, "fresh output", &now())).unwrap();
}

#[test]
fn unfenced_store_keeps_direct_run_behavior() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = Db::open(&dir.path().join("hatch.db")).unwrap();
    let plan = approved_plan(&db);
    // No task row at all: a direct user run has no lease to fence on.
    let version = plan.version as i64;
    let contract = crate::verification::contract(&plan, &plan.steps[0]).unwrap();
    let store = VerificationStore::new(&db);
    assert!(store
        .begin(&plan.id, version, "s1", &contract, VerificationMode::Observe, &now())
        .unwrap());
    store.executed(&executed(&plan, "direct output", &now())).unwrap();
}
