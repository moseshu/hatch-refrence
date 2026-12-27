//! Integration tests for the M0 durable execution unit: lease-guarded
//! writes, per-call resume, and step/event atomicity.

use hatch_core::time::now;
use hatch_store::Db;
use hatch_tasks::{
    EventLog, ExecStatus, StepSpec, TaskStore, UnitCallSpec, UnitContext, UnitStore, DEFAULT_LEASE_TTL_SECS,
};
use serde_json::json;

fn setup() -> (Db, String, hatch_tasks::Lease) {
    let db = Db::open_in_memory().unwrap();
    let store = TaskStore::new(&db);
    let t = now();
    let task = store
        .create("worker", "简报", "daemon", "", 3, None, &t)
        .unwrap();
    let claimed = store
        .start(&task.id, "worker", DEFAULT_LEASE_TTL_SECS, &t)
        .unwrap();
    (db, task.id, claimed.lease().unwrap())
}

fn specs() -> Vec<StepSpec> {
    vec![
        StepSpec {
            step_id: "triage".into(),
            title: "分诊收件箱".into(),
            tool: "triage.run".into(),
            arguments: json!({"mailbox": "fixture"}),
            expected: "收件箱已分诊".into(),
        },
        StepSpec {
            step_id: "brief".into(),
            title: "组装简报".into(),
            tool: "brief.assemble".into(),
            arguments: json!({}),
            expected: "简报已组装".into(),
        },
    ]
}

fn calls() -> Vec<UnitCallSpec> {
    vec![
        UnitCallSpec {
            id: "c1".into(),
            tool: "mail.read".into(),
            arguments: json!({"id": "m201"}),
        },
        UnitCallSpec {
            id: "c2".into(),
            tool: "mail.read".into(),
            arguments: json!({"id": "m202"}),
        },
        UnitCallSpec {
            id: "c3".into(),
            tool: "calendar.read".into(),
            arguments: json!({"day": "tomorrow"}),
        },
    ]
}

#[test]
fn lease_guards_all_unit_writes() {
    let (db, task_id, lease) = setup();
    let units = UnitStore::new(&db);
    let t = now();
    // A stale lease (wrong owner, wrong generation) writes nothing.
    let stale = hatch_tasks::Lease {
        owner: "intruder".into(),
        generation: 99,
    };
    assert!(units.ensure_steps(&task_id, &stale, &specs(), &t).is_err());
    assert!(units
        .begin_unit(&task_id, &stale, "triage", &calls(), &UnitContext::default(), &t)
        .is_err());
    let log = EventLog::new(&db);
    assert!(log
        .append_event(&task_id, &stale, "step_started", "triage", "x", &t)
        .is_err());
    assert!(units
        .record_result(&task_id, &stale, 1, "c1", "mail.read", "ok", "system", &t)
        .is_err());
    // The real lease works.
    let steps = units.ensure_steps(&task_id, &lease, &specs(), &t).unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].step_id, "triage");
    assert_eq!(steps[0].status, ExecStatus::Pending);
    // ensure_steps is idempotent: no duplicate steps.
    let again = units.ensure_steps(&task_id, &lease, &specs(), &t).unwrap();
    assert_eq!(again.len(), 2);
}

#[test]
fn unit_resume_skips_completed_calls() {
    let (db, task_id, lease) = setup();
    let units = UnitStore::new(&db);
    let t = now();
    units.ensure_steps(&task_id, &lease, &specs(), &t).unwrap();
    let step = units.start_step(&task_id, &lease, "triage", &t).unwrap();
    assert_eq!(step.status, ExecStatus::Running);
    assert_eq!(step.attempts, 1);
    let unit = units
        .begin_unit(&task_id, &lease, "triage", &calls(), &UnitContext::default(), &t)
        .unwrap();
    assert_eq!(unit.unit_seq, 1);
    assert_eq!(unit.status, ExecStatus::Pending);
    // Record two of three results; the third stays pending.
    assert!(units
        .record_result(
            &task_id,
            &lease,
            1,
            "c1",
            "mail.read",
            "方案 B 通过",
            "system",
            &t
        )
        .unwrap());
    assert!(units
        .record_result(
            &task_id,
            &lease,
            1,
            "c2",
            "mail.read",
            "预算 5 万",
            "system",
            &t
        )
        .unwrap());
    let pending = units.pending_calls(&task_id, 1).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, "c3");
    // Re-recording the same result is a no-op (dedup by primary key).
    assert!(!units
        .record_result(
            &task_id,
            &lease,
            1,
            "c1",
            "mail.read",
            "方案 B 通过",
            "system",
            &t
        )
        .unwrap());
    assert_eq!(units.unit_results(&task_id, 1).unwrap().len(), 2);
    // Resume position: still on triage, one call left.
    let pos = units.resume_position(&task_id).unwrap().unwrap();
    assert_eq!(pos.step_id, "triage");
    assert_eq!(pos.unit_seq, Some(1));
    assert_eq!(pos.pending_calls.len(), 1);
    // Finish the last call and the unit; then complete the step.
    units
        .record_result(
            &task_id,
            &lease,
            1,
            "c3",
            "calendar.read",
            "项目评审会",
            "system",
            &t,
        )
        .unwrap();
    assert!(units.pending_calls(&task_id, 1).unwrap().is_empty());
    units
        .finish_unit(&task_id, &lease, 1, ExecStatus::Done, 2, 3, &t)
        .unwrap();
    let (done, event) = units
        .complete_step(&task_id, &lease, "triage", ExecStatus::Done, "3 封已读", &t)
        .unwrap();
    assert_eq!(done.status, ExecStatus::Done);
    assert_eq!(event.kind, "step_done");
    assert_eq!(event.seq, 1);
    // Resume position moved to the next step (no unit yet).
    let pos = units.resume_position(&task_id).unwrap().unwrap();
    assert_eq!(pos.step_id, "brief");
    assert_eq!(pos.unit_seq, None);
    // Calls charged outside a unit count, and no step resumes from them.
    for _ in 0..4 {
        assert!(units.reserve_model_call(&task_id, &lease, &t).unwrap());
    }
    assert_eq!(units.total_model_calls(&task_id).unwrap(), 6);
    assert_eq!(units.resume_position(&task_id).unwrap().unwrap(), pos);
}

#[test]
fn a_reserved_model_call_is_counted_once_and_never_given_back() {
    let (db, task_id, lease) = setup();
    let units = UnitStore::new(&db);
    let t = now();
    TaskStore::new(&db).set_budget_leased(&task_id, &lease, 4, &t).unwrap();
    units.ensure_steps(&task_id, &lease, &specs(), &t).unwrap();
    let total = || units.total_model_calls(&task_id).unwrap();
    let reserve = |lease| units.reserve_model_call(&task_id, lease, &t).unwrap();
    let begin = |lease| {
        units
            .begin_unit(&task_id, lease, "triage", &calls(), &UnitContext::default(), &t)
            .unwrap()
            .unit_seq
    };
    let finish = |lease, unit, made| {
        units
            .finish_unit(&task_id, lease, unit, ExecStatus::Done, made, 3, &t)
            .unwrap()
    };

    // This run made two calls and died before its unit was finished.
    assert!(reserve(&lease) && reserve(&lease));
    let unit = begin(&lease);
    assert_eq!(total(), 2);

    // The next run's unit takes over its own calls, not the dead run's.
    let next = hatch_tasks::Lease { generation: lease.generation + 1, ..lease.clone() };
    db.conn()
        .execute("UPDATE tasks SET lease_generation = lease_generation + 1", [])
        .unwrap();
    assert!(reserve(&next));
    finish(&next, unit, 1);
    assert_eq!(total(), 3);
    // Recording the same count again changes nothing.
    finish(&next, unit, 1);
    assert_eq!(total(), 3);

    // The budget covers all runs, and a refused call leaves no trace.
    assert!(reserve(&next));
    assert!(!reserve(&next));
    assert_eq!(total(), 4);

    // Calls nobody reserved (an offline script's) are still added.
    let other = begin(&next);
    finish(&next, other, 3);
    assert_eq!(total(), 6);
}

/// A run that no longer holds its task may not call a model for it.
#[test]
fn only_the_run_that_holds_the_task_reserves_model_calls() {
    let (db, task_id, lease) = setup();
    let store = TaskStore::new(&db);
    let units = UnitStore::new(&db);
    let t = now();
    let refused = |lease: &hatch_tasks::Lease| {
        let result = units.reserve_model_call(&task_id, lease, &t);
        assert!(matches!(result, Err(hatch_core::Error::Cancelled(_))), "{result:?}");
    };
    let other = hatch_tasks::Lease { owner: "other".into(), ..lease.clone() };
    let older = hatch_tasks::Lease { generation: lease.generation - 1, ..lease.clone() };
    refused(&other);
    refused(&older);
    assert!(units.reserve_model_call(&task_id, &lease, &t).unwrap());
    store.pause(&task_id, "", &t).unwrap();
    refused(&lease);
    store.cancel(&task_id, "", &t).unwrap();
    refused(&lease);
    assert_eq!(units.total_model_calls(&task_id).unwrap(), 1);
}

#[test]
fn events_are_sequential_and_cursorable() {
    let (db, task_id, lease) = setup();
    let units = UnitStore::new(&db);
    let log = EventLog::new(&db);
    let t = now();
    units.ensure_steps(&task_id, &lease, &specs(), &t).unwrap();
    let e1 = log
        .append_event(&task_id, &lease, "task_started", "", "开始", &t)
        .unwrap();
    let e2 = log
        .append_event(&task_id, &lease, "step_started", "triage", "分诊开始", &t)
        .unwrap();
    assert_eq!((e1.seq, e2.seq), (1, 2));
    let all = log.events_since(&task_id, 0, 100).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].kind, "task_started");
    // A reconnect from cursor 1 sees only the second event.
    let after = log.events_since(&task_id, 1, 100).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].kind, "step_started");
    assert!(log.events_since(&task_id, 2, 100).unwrap().is_empty());
}

#[test]
fn resume_position_is_none_when_all_steps_done() {
    let (db, task_id, lease) = setup();
    let units = UnitStore::new(&db);
    let t = now();
    units.ensure_steps(&task_id, &lease, &specs(), &t).unwrap();
    for step in ["triage", "brief"] {
        units.start_step(&task_id, &lease, step, &t).unwrap();
        units
            .complete_step(&task_id, &lease, step, ExecStatus::Done, "ok", &t)
            .unwrap();
    }
    assert_eq!(units.resume_position(&task_id).unwrap(), None);
}

/// Rows an earlier version left: a delegation took the name of one of the
/// task's own steps, and the task ran that step on it. What was done stays
/// done, wherever the row is and however many of them there are.
#[test]
fn a_step_already_done_on_a_delegated_row_is_kept() {
    // (place, step, attempts, status) of the delegated rows.
    let left: [&[(i64, &str, i64, &str)]; 3] = [
        &[(0, "triage", 1, "done")],
        &[(0, "other", 0, "pending"), (1, "triage", 1, "done")],
        &[(0, "triage", 0, "pending"), (3, "triage", 1, "done"), (4, "brief", 0, "pending")],
    ];
    for rows in left {
        let (db, task_id, lease) = setup();
        for (idx, step, attempts, status) in rows {
            db.conn()
                .execute(
                    "INSERT INTO task_steps(task_id, idx, step_id, title, tool, attempts, status, output, receipt_id, created_at, updated_at) VALUES(?1,?2,?3,'子任务','delegate.child',?4,?5,'结论','r1','t','t')",
                    hatch_store::params![task_id, idx, step, attempts, status],
                )
                .unwrap();
        }
        let units = UnitStore::new(&db);
        let steps = units.ensure_steps(&task_id, &lease, &specs(), &now()).unwrap();
        let own: Vec<_> = steps.iter().filter(|s| s.tool != "delegate.child").collect();
        let ids: Vec<&str> = own.iter().map(|s| s.step_id.as_str()).collect();
        assert_eq!(ids, ["triage", "brief"], "{rows:?}");
        let done = own[0];
        assert_eq!((done.idx, done.title.as_str()), (0, "分诊收件箱"), "{rows:?}");
        assert_eq!(done.arguments, json!({"mailbox": "fixture"}), "{rows:?}");
        assert_eq!((done.status, done.attempts), (ExecStatus::Done, 1), "{rows:?}");
        assert_eq!((done.output.as_str(), done.receipt_id.as_str()), ("结论", "r1"), "{rows:?}");
        assert_eq!(own[1].status, ExecStatus::Pending, "{rows:?}");
        // The other delegated step is still there, behind them.
        let others = rows.iter().filter(|(_, step, ..)| *step == "other").count();
        assert_eq!(steps.len(), 2 + others, "{rows:?}");
        let again = units.ensure_steps(&task_id, &lease, &specs(), &now()).unwrap();
        assert_eq!(again, steps, "{rows:?}");
    }
}

#[test]
fn simulated_calls_are_counted_apart_from_the_budget() {
    let (db, task_id, lease) = setup();
    let units = UnitStore::new(&db);
    let t = now();
    TaskStore::new(&db).set_budget_leased(&task_id, &lease, 2, &t).unwrap();
    units.ensure_steps(&task_id, &lease, &specs(), &t).unwrap();
    let begin = || {
        units
            .begin_unit(&task_id, &lease, "triage", &calls(), &UnitContext::default(), &t)
            .unwrap()
            .unit_seq
    };
    let offline = begin();
    units
        .finish_simulated_unit(&task_id, &lease, offline, ExecStatus::Done, 9, 1, &t)
        .unwrap();
    assert_eq!(units.total_simulated_calls(&task_id).unwrap(), 9);
    assert_eq!(units.total_model_calls(&task_id).unwrap(), 0);

    // The whole budget is left for a model, and holds for it.
    let live = begin();
    assert!(units.reserve_model_call(&task_id, &lease, &t).unwrap());
    assert!(units.reserve_model_call(&task_id, &lease, &t).unwrap());
    assert!(!units.reserve_model_call(&task_id, &lease, &t).unwrap());
    units.finish_unit(&task_id, &lease, live, ExecStatus::Done, 2, 1, &t).unwrap();
    assert_eq!(units.total_model_calls(&task_id).unwrap(), 2);
    assert_eq!(units.total_simulated_calls(&task_id).unwrap(), 9);
}
