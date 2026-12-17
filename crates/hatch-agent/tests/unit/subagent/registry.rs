use super::super::store::RunStatus;
use super::*;

fn registry() -> ChildRegistry {
    ChildRegistry::new(Arc::new(Db::open_in_memory().unwrap()))
}

fn entry(session: &str, parent_ref: &str) -> RegistryEntry {
    RegistryEntry {
        cancel: CancelToken::new(),
        steer: tokio::sync::mpsc::channel(STEER_QUEUE_CAP).0,
        session: session.to_string(),
        parent_ref: parent_ref.to_string(),
    }
}

#[test]
fn steer_outcomes() {
    let reg = registry();
    assert_eq!(reg.steer("sa_nope", "x".into()), SteerOutcome::NotRunning);
    let (tx, mut rx) = tokio::sync::mpsc::channel(STEER_QUEUE_CAP);
    assert!(reg.register(
        "sa_1",
        RegistryEntry { cancel: CancelToken::new(), steer: tx, session: "s".into(), parent_ref: "session:s".into() },
    ));
    assert_eq!(reg.steer("sa_1", "第一条".into()), SteerOutcome::Queued);
    assert_eq!(rx.try_recv().unwrap(), "第一条");
    // Fill the queue: the next send is refused, not blocked.
    for i in 0..STEER_QUEUE_CAP {
        assert_eq!(reg.steer("sa_1", format!("m{i}")), SteerOutcome::Queued);
    }
    assert_eq!(reg.steer("sa_1", "溢出".into()), SteerOutcome::Full);
    // Receiver gone (session ended): reported as not running.
    drop(rx);
    assert_eq!(reg.steer("sa_1", "x".into()), SteerOutcome::NotRunning);
}

#[test]
fn register_cancel_and_counts() {
    let reg = registry();
    assert!(reg.register("sa_1", entry("s", "session:s")));
    assert!(!reg.register("sa_1", entry("s", "session:s")), "duplicate start is refused");
    assert!(reg.contains("sa_1"));
    reg.register("sa_2", entry("s", "session:s"));
    reg.register("sa_3", entry("t", "session:t"));
    assert_eq!(reg.running_for("session:s"), 2);
    assert_eq!(reg.running_for("session:t"), 1);
    assert!(reg.cancel("sa_1"));
    assert!(!reg.cancel("sa_nope"));
    let token = reg.running.lock().unwrap().get("sa_1").unwrap().cancel.clone();
    assert!(token.is_cancelled());
    reg.unregister("sa_1");
    assert!(!reg.contains("sa_1"));
    assert_eq!(reg.running_for("session:s"), 1);
}

#[test]
fn reconcile_marks_only_dead_runs_interrupted() {
    let db = Db::open_in_memory().unwrap();
    let store = RunStore::new(&db);
    let now = hatch_core::time::now();
    // A stale in-process run (no child pid): its owner is gone.
    store.create("sa_dead", "session:s", "s", 1, "explore", "旧任务", RunStatus::Running, &now).unwrap();
    // A run whose child is this very test process: still alive.
    store.create("sa_live", "session:s", "s", 1, "explore", "活任务", RunStatus::Running, &now).unwrap();
    store.set_child_pid("sa_live", std::process::id()).unwrap();
    // A finished run is never touched.
    store.create("sa_done", "session:s", "s", 1, "explore", "已完成", RunStatus::Completed, &now).unwrap();
    let reg = registry();
    let n = reconcile_runs(&db, Some(&reg), "session:s", &now);
    assert_eq!(n, 1);
    assert_eq!(store.get("sa_dead").unwrap().unwrap().status, RunStatus::Interrupted);
    assert_eq!(store.get("sa_live").unwrap().unwrap().status, RunStatus::Running);
    assert_eq!(store.get("sa_done").unwrap().unwrap().status, RunStatus::Completed);
    // The interrupted run's handoff is waiting for the next turn…
    let pending = store.take_handoffs("session:s").unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].run_id, "sa_dead");
    assert!(pending[0].handoff.contains("interrupted"));
    // …taking does not consume it (a crash before persist re-delivers)…
    assert_eq!(store.take_handoffs("session:s").unwrap().len(), 1);
    // …and only the explicit mark after persist ends delivery.
    store.mark_delivered("sa_dead").unwrap();
    assert!(store.take_handoffs("session:s").unwrap().is_empty());
}
