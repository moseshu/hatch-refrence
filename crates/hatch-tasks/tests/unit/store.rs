use super::*;
use hatch_core::time::now;

#[test]
fn create_defaults_to_queued() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    let task = store
        .create("worker", "发日报", "daemon", "", 3, None, &t)
        .unwrap();
    assert!(task.id.starts_with("tsk_"));
    assert_eq!(task.status, TaskStatus::Queued);
    assert_eq!(task.retries, 0);
    assert_eq!(task.max_retries, 3);
    assert_eq!(task.last_heartbeat, to_rfc3339(&t));
    assert_eq!(task.finished_at, None);
    assert_eq!(task.idempotency_key, None);
    // M0: no lease yet, not blocked.
    assert_eq!(task.lease_owner, "");
    assert_eq!(task.lease_generation, 0);
    assert_eq!(task.lease_expires_at, "");
    assert_eq!(task.blocked_kind, BlockedKind::None);
    assert_eq!(task.lease(), None);
}

/// M0: eight workers race to claim one queued task — exactly one
/// wins. This is the test the old read-then-update `start` failed:
/// two threads could both read `queued` before either wrote.
#[test]
fn concurrent_claim_exactly_one_winner() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    let task = store
        .create("worker", "竞态", "daemon", "", 3, None, &t)
        .unwrap();
    let id = task.id.clone();
    // Pre-bind the shared reference: a `move` closure that writes
    // `&db` would otherwise try to move the owned `Db` (and `store`
    // already borrows it).
    let db_ref = &db;
    let results: Vec<_> = std::thread::scope(|s| {
        (0..8)
            .map(|i| {
                let id = id.clone();
                s.spawn(move || {
                    let t = now();
                    TaskStore::new(db_ref).start(&id, &format!("worker-{i}"), 60, &t)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(results.iter().filter(|r| r.is_err()).count(), 7);
    let winner = store.get(&id).unwrap().unwrap();
    assert_eq!(winner.status, TaskStatus::Running);
    assert_eq!(winner.lease_generation, 1);
    assert!(!winner.lease_owner.is_empty());
}

/// M0: a stale lease writes nothing. A claims (TTL 1s); B cannot
/// claim or reclaim while the lease is valid; after expiry B
/// reclaims (generation 2) and A's heartbeat + finish are rejected,
/// while B finishes cleanly.
#[test]
fn stale_lease_writes_rejected_and_reclaim_works() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t0 = now();
    let task = store
        .create("worker", "租约", "daemon", "", 3, None, &t0)
        .unwrap();
    let a = store.start(&task.id, "worker-a", 1, &t0).unwrap();
    let lease_a = a.lease().unwrap();
    assert_eq!(lease_a.generation, 1);
    assert!(store.start(&task.id, "worker-b", 60, &t0).is_err());
    assert!(store.reclaim(&task.id, "worker-b", 60, &t0).is_err());
    // A's heartbeat still works (only the generation guards it) and
    // extends the expiry by the stored TTL.
    let t1 = t0 + Duration::seconds(1);
    let a2 = store.heartbeat(&task.id, &lease_a, &t1).unwrap();
    assert_eq!(a2.lease_generation, 1);
    // After the extended expiry, B reclaims; A's lease is stale.
    let t2 = t1 + Duration::seconds(2);
    let b = store.reclaim(&task.id, "worker-b", 60, &t2).unwrap();
    let lease_b = b.lease().unwrap();
    assert_eq!(lease_b.owner, "worker-b");
    assert_eq!(lease_b.generation, 2);
    assert!(store.heartbeat(&task.id, &lease_a, &t2).is_err());
    assert!(store.finish(&task.id, Some(&lease_a), &t2).is_err());
    assert!(store
        .fail(&task.id, Some(&lease_a), "旧主失败", &t2)
        .is_err());
    let done = store.finish(&task.id, Some(&lease_b), &t2).unwrap();
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.finished_at.is_some());
}

/// M0: `block` records the structured reason and `unblock` clears
/// it in the same UPDATE that re-issues the lease.
#[test]
fn block_records_kind_and_unblock_clears_it() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    let task = store
        .create("worker", "阻塞", "daemon", "", 3, None, &t)
        .unwrap();
    let running = store.start(&task.id, "worker-a", 60, &t).unwrap();
    let lease = running.lease().unwrap();
    let blocked = store
        .block(&task.id, Some(&lease), BlockedKind::Approval, "等审批", &t)
        .unwrap();
    assert_eq!(blocked.status, TaskStatus::Blocked);
    assert_eq!(blocked.blocked_kind, BlockedKind::Approval);
    let back = store.unblock(&task.id, "worker-a", 60, &t).unwrap();
    assert_eq!(back.status, TaskStatus::Running);
    assert_eq!(back.blocked_kind, BlockedKind::None);
    assert_eq!(back.lease_generation, 2);
}

/// M0: cancel is terminal, needs no lease (control plane), and
/// nothing moves out of it afterwards.
#[test]
fn cancel_is_terminal_and_needs_no_lease() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    let task = store
        .create("worker", "取消", "daemon", "", 3, None, &t)
        .unwrap();
    let cancelled = store.cancel(&task.id, "用户取消", &t).unwrap();
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
    assert!(cancelled.status.is_terminal());
    assert!(cancelled.finished_at.is_some());
    assert!(store.start(&task.id, "worker-a", 60, &t).is_err());
    assert!(store.cancel(&task.id, "再取消", &t).is_err());
    // A cancelled task is not open (reconcile never sees it).
    assert!(store.open().unwrap().iter().all(|t| t.id != task.id));
}

/// M1: re-submitting the same idempotency key returns the same task
/// id — sequentially and under eight-way concurrency (the old
/// check-then-insert raced: two threads could both miss and the
/// second INSERT failed on the UNIQUE column).
#[test]
fn create_is_idempotent_on_key_sequential_and_concurrent() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    let first = store
        .create("worker", "幂等", "daemon", "", 3, Some("k-dup"), &t)
        .unwrap();
    let second = store
        .create("worker", "幂等", "daemon", "", 3, Some("k-dup"), &t)
        .unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(store.list(None, 100).unwrap().len(), 1);

    let db_ref = &db;
    let results: Vec<_> = std::thread::scope(|s| {
        (0..8)
            .map(|_| {
                s.spawn(move || {
                    let t = now();
                    TaskStore::new(db_ref).create(
                        "worker",
                        "竞态提交",
                        "daemon",
                        "",
                        3,
                        Some("k-race"),
                        &t,
                    )
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
    let ids: Vec<_> = results.iter().map(|r| r.as_ref().unwrap().id.clone()).collect();
    assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");
    let keyed = store.get_by_key("k-race").unwrap().unwrap();
    assert_eq!(keyed.id, ids[0]);
    assert_eq!(store.list(None, 100).unwrap().len(), 2);
}

/// M1: the plan version only moves from the expected value — a
/// stale command is rejected and the version does not change.
#[test]
fn bump_plan_version_is_conditional_on_expected() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    let task = store
        .create("worker", "版本", "daemon", "", 3, None, &t)
        .unwrap();
    assert_eq!(task.plan_version, 1);
    let err = store.bump_plan_version(&task.id, 2, &t).unwrap_err();
    assert!(err.to_string().contains("v1"), "{err}");
    assert_eq!(store.get(&task.id).unwrap().unwrap().plan_version, 1);
    let v2 = store.bump_plan_version(&task.id, 1, &t).unwrap();
    assert_eq!(v2.plan_version, 2);
    let v3 = store.bump_plan_version(&task.id, 2, &t).unwrap();
    assert_eq!(v3.plan_version, 3);
    // Terminal tasks cannot change plans.
    let done_task = store
        .create("worker", "完成", "daemon", "", 3, None, &t)
        .unwrap();
    store.start(&done_task.id, "w", 60, &t).unwrap();
    let lease = store.get(&done_task.id).unwrap().unwrap().lease().unwrap();
    store.finish(&done_task.id, Some(&lease), &t).unwrap();
    assert!(store.bump_plan_version(&done_task.id, 1, &t).is_err());
}

/// M1: the budget is settable while queued / waiting / blocked,
/// never while running or terminal.
#[test]
fn set_budget_guards_running_and_terminal() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    let task = store
        .create("worker", "预算", "daemon", "", 3, None, &t)
        .unwrap();
    assert_eq!(task.max_model_calls, 0);
    let budgeted = store.set_budget(&task.id, 10, &t).unwrap();
    assert_eq!(budgeted.max_model_calls, 10);
    let running = store.start(&task.id, "w", 60, &t).unwrap();
    assert!(store.set_budget(&task.id, 5, &t).is_err());
    let lease = running.lease().unwrap();
    store.finish(&task.id, Some(&lease), &t).unwrap();
    assert!(store.set_budget(&task.id, 5, &t).is_err());
    // Plan linking has the same terminal guard.
    assert!(store.set_plan_id(&task.id, "plan_x", &t).is_err());
    let other = store
        .create("worker", "关联", "daemon", "", 3, None, &t)
        .unwrap();
    let linked = store.set_plan_id(&other.id, "plan_x", &t).unwrap();
    assert_eq!(linked.plan_id, "plan_x");
}

/// A task that stopped for a human goes on when the user resumes it.
#[test]
fn resume_releases_a_task_that_stopped_for_a_human() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    let task = store
        .create("worker", "核查", "daemon", "", 3, None, &t)
        .unwrap();
    let lease = store.start(&task.id, "w", 60, &t).unwrap().lease().unwrap();
    store
        .block(&task.id, Some(&lease), BlockedKind::MissingInfo, "请核查", &t)
        .unwrap();
    let back = store.resume(&task.id, "已核查", &t).unwrap();
    assert_eq!(back.status, TaskStatus::Queued);
    assert_eq!(back.blocked_kind, BlockedKind::None);
}

/// P0 (product closed loop): only a user-paused task resumes to
/// queued — a task blocked on an approval, a waiting task, and a
/// terminal task are all refused, and a resumed task claims again
/// via `start`.
#[test]
fn resume_only_unpauses_a_paused_task() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    // Queued and waiting tasks cannot resume.
    let queued = store
        .create("worker", "排队", "daemon", "", 3, None, &t)
        .unwrap();
    assert!(store.resume(&queued.id, "恢复", &t).is_err());
    // Paused → queued → claimable again.
    let paused = store
        .create("worker", "暂停", "daemon", "", 3, None, &t)
        .unwrap();
    let blocked = store.pause(&paused.id, "用户暂停", &t).unwrap();
    assert_eq!(blocked.status, TaskStatus::Blocked);
    assert_eq!(blocked.blocked_kind, BlockedKind::Paused);
    let back = store.resume(&paused.id, "用户恢复", &t).unwrap();
    assert_eq!(back.status, TaskStatus::Queued);
    assert_eq!(back.blocked_kind, BlockedKind::None);
    let running = store.start(&paused.id, "w", 60, &t).unwrap();
    assert_eq!(running.status, TaskStatus::Running);
    // Blocked on an approval is not a pause: resume refuses.
    let lease = running.lease().unwrap();
    let approval_blocked = store
        .block(
            &paused.id,
            Some(&lease),
            BlockedKind::Approval,
            "等审批",
            &t,
        )
        .unwrap();
    assert_eq!(approval_blocked.blocked_kind, BlockedKind::Approval);
    assert!(store.resume(&paused.id, "恢复", &t).is_err());
    // Terminal tasks never resume: unblock back to running first
    // (`finish` requires Running), then finish.
    let running = store.unblock(&paused.id, "w", 60, &t).unwrap();
    assert_eq!(running.status, TaskStatus::Running);
    let lease2 = running.lease().unwrap();
    store.finish(&paused.id, Some(&lease2), &t).unwrap();
    assert!(store.resume(&paused.id, "恢复", &t).is_err());
}

/// A runner beating with the time it was claimed at must not undo a
/// fresher beat: the watchdog would take a live task for a dead one.
#[test]
fn heartbeat_never_moves_the_clock_back() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let claimed_at = now();
    let task = store.create("worker", "长任务", "daemon", "", 3, None, &claimed_at).unwrap();
    let lease = store.start(&task.id, "worker", 60, &claimed_at).unwrap().lease().unwrap();
    let fresh = store
        .heartbeat(&task.id, &lease, &(claimed_at + Duration::seconds(600)))
        .unwrap();
    let after = store.heartbeat(&task.id, &lease, &claimed_at).unwrap();
    assert_eq!(after.last_heartbeat, fresh.last_heartbeat);
    assert_eq!(after.lease_expires_at, fresh.lease_expires_at);
}
