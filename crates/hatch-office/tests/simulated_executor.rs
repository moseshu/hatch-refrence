//! An executor of a made-up world changes that world only.

use hatch_connectors::CalendarRepo;
use hatch_core::time::now;
use hatch_office::{CreateEventExecutor, SimulatedExecutor};
use hatch_policy::{ActionClass, ActionLedger, ApprovalQueue, NewApproval};
use hatch_store::Db;
use hatch_tools::{execute_approved, ExecOutcome, ExecutorRegistry};
use serde_json::{json, Value};
use std::sync::Arc;

fn approved(db: &Db, kind: &str, payload: Value) -> String {
    let q = ApprovalQueue::new(db);
    let new = NewApproval {
        turn_id: String::new(),
        idempotency_key: format!("k-{kind}"),
        kind: kind.into(),
        class: ActionClass::SendMessage,
        title: "t".into(),
        preview: "p".into(),
        payload,
        reasons: vec![],
        origin: "test".into(),
        ttl: chrono::Duration::hours(1),
    };
    let id = q.submit(&new, &now()).unwrap().id().to_string();
    q.decide(&id, true, "", &now()).unwrap();
    id
}

/// An event of a made-up world is written to that world's calendar.
#[test]
fn a_simulated_executor_changes_only_its_own_data() {
    let db = Db::open_in_memory().unwrap();
    let data = db.sandbox("t1").unwrap();
    let reg = ExecutorRegistry::new()
        .with(Arc::new(SimulatedExecutor::new(Arc::new(CreateEventExecutor), data.clone())));
    let event = json!({"uid": "evt_1", "title": "评审", "starts_at": "2026-11-04T07:00:00Z", "ends_at": "2026-11-04T08:00:00Z",
                       "location": "", "attendees": []});
    let id = approved(&db, "create_event", event);
    assert!(matches!(execute_approved(&db, &reg, &id, &now()).unwrap(), ExecOutcome::Executed(_)));
    assert!(CalendarRepo::new(&db).all().unwrap().is_empty());
    assert_eq!(CalendarRepo::new(&data).all().unwrap().len(), 1);
    // What was done is still on record where the approval is.
    assert_eq!(ActionLedger::new(&db).status("k-create_event").unwrap().as_deref(), Some("done"));
}
