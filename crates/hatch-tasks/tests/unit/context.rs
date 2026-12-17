use super::*;
use hatch_store::Db;

fn now() -> Timestamp {
    hatch_core::time::now()
}

#[test]
fn save_load_roundtrip_and_dedupe() {
    let db = Db::open_in_memory().unwrap();
    let tasks = crate::TaskStore::new(&db);
    let task = tasks
        .create("test", "安排面试", "worker", "", 3, None, &now())
        .unwrap();
    let id = task.id.as_str();
    let store = TaskContextStore::new(&db);
    let ctx = TaskContext {
        task_id: id.into(),
        goal: "安排面试".into(),
        facts: vec!["候选人：李婷".into()],
        constraints: vec!["不得向未确认地址发邮件".into()],
        evidence: vec![EvidenceRef::new("mail", "m1", "李婷的回复")],
        open_items: vec!["等王宇回复".into()],
    };
    store.save(&ctx, &now()).unwrap();
    let loaded = store.load(id).unwrap().unwrap();
    assert_eq!(loaded, ctx);
    // Idempotent adds: a second identical add changes nothing.
    store.add_fact(id, "候选人：李婷", &now()).unwrap();
    store
        .add_evidence(id, &EvidenceRef::new("mail", "m1", "李婷的回复"), &now())
        .unwrap();
    let loaded = store.load(id).unwrap().unwrap();
    assert_eq!(loaded.facts.len(), 1);
    assert_eq!(loaded.evidence.len(), 1);
    // Close the open item.
    store.close_open_item(id, "等王宇回复", &now()).unwrap();
    assert!(store.load(id).unwrap().unwrap().open_items.is_empty());
    // Unknown task: no context.
    assert!(store.load("tsk_missing").unwrap().is_none());
    // Saving for an unknown task is refused (no orphan rows).
    let orphan = TaskContext {
        task_id: "tsk_missing".into(),
        goal: "x".into(),
        ..Default::default()
    };
    assert!(store.save(&orphan, &now()).is_err());
}

#[test]
fn remaining_budget_comes_from_the_ledger() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskContextStore::new(&db);
    // No budget cap: unlimited.
    let view = store.view("tsk_y", 0).unwrap();
    assert_eq!(view.remaining_budget, None);
    assert_eq!(view.model_calls_used, 0);
    // A cap with no calls yet: the full remainder.
    let view = store.view("tsk_y", 10).unwrap();
    assert_eq!(view.remaining_budget, Some(10));
}
