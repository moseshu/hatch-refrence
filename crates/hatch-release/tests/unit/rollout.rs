use super::*;
use hatch_store::Db;

fn now() -> Timestamp {
    hatch_core::time::now()
}

#[test]
fn assignment_is_deterministic_and_sticky() {
    let r = Rollout {
        release_id: "rel_x".into(),
        stages: vec![10, 50, 100],
        stage_idx: 0,
        killed: false,
        created_at: String::new(),
    };
    // Same task id, same answer, every time.
    assert_eq!(assign("tsk_a", &r), assign("tsk_a", &r));
    // At 100% everything is in; killed, nothing is in.
    let mut full = r.clone();
    full.stage_idx = 2;
    assert!(assign("tsk_a", &full));
    let mut dead = r.clone();
    dead.killed = true;
    assert!(!assign("tsk_a", &dead));
    // At 10%, a spread of ids splits both ways.
    let ids: Vec<String> = (0..200).map(|i| format!("tsk_{i}")).collect();
    let inside = ids.iter().filter(|id| assign(id, &r)).count();
    assert!(inside > 0 && inside < 200, "10% split: {inside}/200");
}

#[test]
fn stage_validation_and_lifecycle() {
    let db = Db::open_in_memory().unwrap();
    let store = RolloutStore::new(&db);
    assert!(store.create("rel_x", &[], &now()).is_err());
    assert!(store.create("rel_x", &[0], &now()).is_err());
    assert!(store.create("rel_x", &[50, 10], &now()).is_err());
    assert!(store.create("rel_x", &[10, 10], &now()).is_err());
    let r = store.create("rel_x", &[10, 50, 100], &now()).unwrap();
    assert_eq!(r.current_percent(), 10);
    let r = store.advance("rel_x").unwrap();
    assert_eq!(r.current_percent(), 50);
    let r = store.advance("rel_x").unwrap();
    assert_eq!(r.current_percent(), 100);
    assert!(store.advance("rel_x").is_err());
    let r = store.kill("rel_x").unwrap();
    assert_eq!(r.current_percent(), 0);
    assert!(!assign("tsk_a", &r));
    // Re-creating a rollout resets it.
    let r = store.create("rel_x", &[50, 100], &now()).unwrap();
    assert_eq!(r.current_percent(), 50);
    assert!(!r.killed);
}
