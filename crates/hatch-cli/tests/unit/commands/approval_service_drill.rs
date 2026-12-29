//! Acceptance drills for the P0 approval unification (plan-3 item 1):
//! one task-bound execution service shared by the CLI, the HTTP API
//! and the worker recovery path. Every drill runs on the scripted
//! model and test-double executors — no real account, no `--live`.
//!
//! (a) stale plan version — refused, approval invalidated, nothing sent;
//! (b) cancelled task — refused (including a late-linked approval),
//!     nothing sent;
//! (c) concurrent approve — exactly one execution;
//! (d) executor selection — a fixture task acts on its own made-up
//!     world, any other through the server; `--dry-run` of an action
//!     that would really happen is refused and stays open;
//! (e) receipt lost — the send happened once, the approval needs
//!     human review, and no later approve/recovery resends;
//! (f) definite refusal vs unknown outcome — different branches,
//!     only the definite failure is retryable;
//! (g) worker resume — a decision persisted before a crash is
//!     executed by the resumed worker through the same service.

#![cfg(test)]

use super::approval_service::{ApprovalService, ServiceOutcome};
use super::approval_service_drill_helpers::*;
use super::task_control::cancel_task;
use super::task_worker::{run_worker, KillPoint, WorkerOpts};
use hatch_core::time::parse_rfc3339;
use hatch_eval::World;
use hatch_plan::{latest_plan_approval, PlanStatus, PlanStore};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_tasks::{EventLog, TaskStatus, TaskStore, UnitStore};
use hatch_tools::ActionExecutor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tempfile::TempDir;

impl<'a> ApprovalService<'a> {
    pub(super) fn with_executor(app: &'a crate::app::App, executor: Arc<dyn ActionExecutor>) -> Self {
        let mut service = Self::new(app);
        service.extra = Some(executor);
        service
    }
}

fn world_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/meeting-brief")
}

#[test]
fn stale_version_approval_is_refused_and_invalidated() {
    let (db, app, _home, now) = setup();
    let sent = Arc::new(AtomicUsize::new(0));
    let task = make_task(&db, "meeting-brief", "fixture", &now);
    let id = outside_action(&db, "p0-a", &now);
    link(&db, &task, &id, &now);
    // The plan moved on after the approval was bound.
    TaskStore::new(&db).bump_plan_version(&task, 1, &now).unwrap();
    let outcome = ApprovalService::with_executor(&app, stub(&sent, succeeds))
    .approve_and_execute(&id, "", false, &now)
    .unwrap();
    assert!(
        matches!(outcome, ServiceOutcome::Refused(_)),
        "stale approval must be refused, got {outcome:?}"
    );
    assert_eq!(
        ApprovalQueue::new(&db).get(&id).unwrap().status,
        ApprovalStatus::Invalidated,
        "a refused stale approval is invalidated so no other path can run it"
    );
    assert_eq!(sent.load(Ordering::SeqCst), 0, "nothing may execute");
}

#[test]
fn cancelled_task_approval_is_refused() {
    let (db, app, _home, now) = setup();
    let sent = Arc::new(AtomicUsize::new(0));
    let task = make_task(&db, "react", "fixture", &now);
    let before = outside_action(&db, "p0-b1", &now);
    link(&db, &task, &before, &now);
    cancel_task(&db, &task, "drill cancel", &now).unwrap();
    // A late-linked approval (linked after the cancel, e.g. a race
    // with the cancellation) must be refused by the service guard
    // itself, not only by the cancel path.
    let late = outside_action(&db, "p0-b2", &now);
    link(&db, &task, &late, &now);
    let service = ApprovalService::with_executor(&app, stub(&sent, succeeds));
    for id in [&before, &late] {
        let outcome = service.approve_and_execute(id, "", false, &now).unwrap();
        assert!(
            matches!(outcome, ServiceOutcome::Refused(_)),
            "approval on a cancelled task must be refused, got {outcome:?}"
        );
        assert_eq!(
            ApprovalQueue::new(&db).get(id).unwrap().status,
            ApprovalStatus::Invalidated
        );
    }
    assert_eq!(sent.load(Ordering::SeqCst), 0, "nothing may execute");
}

#[test]
fn concurrent_approve_executes_once() {
    let (db, app, _home, now) = setup();
    let task = make_task(&db, "react", "fixture", &now);
    let id = outside_action(&db, "p0-c", &now);
    link(&db, &task, &id, &now);
    let sent = Arc::new(AtomicUsize::new(0));
    let started = Arc::new((Mutex::new(false), Condvar::new()));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    // Blocks inside the action until the gate opens, so the second attempt
    // comes exactly while the first is in flight.
    let (entered, opened) = (Arc::clone(&started), Arc::clone(&gate));
    let executor = stub(&sent, move || {
        let (lock, cvar) = &*entered;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
        let (lock, cvar) = &*opened;
        let guard = lock.lock().unwrap();
        let _ = cvar.wait_timeout_while(guard, Duration::from_secs(10), |open| !*open).unwrap();
        succeeds()
    });
    let (first, second) = std::thread::scope(|s| {
        let h1 = s.spawn(|| {
            ApprovalService::with_executor(&app, Arc::clone(&executor))
                .approve_and_execute(&id, "", false, &now)
                .unwrap()
        });
        // Wait until the first attempt is inside the action (decided,
        // ledger entry open) before staging the second one.
        {
            let (lock, cvar) = &*started;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = cvar
                    .wait_timeout(guard, Duration::from_secs(10))
                    .unwrap()
                    .0;
            }
            assert!(*guard, "first approve did not reach the executor");
        }
        let h2 = s.spawn(|| {
            ApprovalService::with_executor(&app, Arc::clone(&executor))
                .approve_and_execute(&id, "", false, &now)
                .unwrap()
        });
        // The second request finds the approval already approved and
        // is refused — it never reaches the executor.
        let second = h2.join().unwrap();
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        (h1.join().unwrap(), second)
    });
    assert!(
        matches!(first, ServiceOutcome::Executed(_)),
        "first approve executes, got {first:?}"
    );
    assert!(
        matches!(second, ServiceOutcome::Refused(_)),
        "concurrent second approve is refused, got {second:?}"
    );
    assert_eq!(sent.load(Ordering::SeqCst), 1, "exactly one send");
}

/// A made-up world has its own mail and calendar; whatever else is approved
/// goes through the server.
#[test]
fn a_dry_run_carries_out_only_what_stays_on_this_machine() {
    let (db, app, _home, now) = setup();
    let ran = Arc::new(AtomicUsize::new(0));
    let service = ApprovalService::with_executor(&app, stub(&ran, succeeds));
    let status = |id: &str| ApprovalQueue::new(&db).get(id).unwrap().status;

    let real = outside_action(&db, "p0-d1", &now);
    let refused = service.approve_and_execute(&real, "", true, &now).unwrap();
    assert!(matches!(refused, ServiceOutcome::Refused(_)), "{refused:?}");
    assert_eq!((ran.load(Ordering::SeqCst), status(&real)), (0, ApprovalStatus::Pending));
    let done = service.approve_and_execute(&real, "", false, &now).unwrap();
    assert!(matches!(done, ServiceOutcome::Executed(_)), "{done:?}");
    assert_eq!((ran.load(Ordering::SeqCst), status(&real)), (1, ApprovalStatus::Executed));

    let task = make_task(&db, "meeting-brief", "fixture", &now);
    for (key, dry_run) in [("p0-d2", false), ("p0-d3", true)] {
        let mail = email_approval(&db, key, &now);
        link(&db, &task, &mail, &now);
        let done = service.approve_and_execute(&mail, "", dry_run, &now).unwrap();
        assert!(matches!(done, ServiceOutcome::Executed(_)), "{done:?}");
    }
    assert_eq!(outbox_files(&app), 2);
}

#[test]
fn receipt_lost_is_ambiguous_and_never_resent() {
    let (db, app, _home, now) = setup();
    let sent = Arc::new(AtomicUsize::new(0));
    let task = make_task(&db, "react", "fixture", &now);
    let id = outside_action(&db, "p0-e", &now);
    link(&db, &task, &id, &now);
    let service = ApprovalService::with_executor(&app, stub(&sent, loses_the_receipt));
    let outcome = service.approve_and_execute(&id, "", false, &now).unwrap();
    assert!(
        matches!(outcome, ServiceOutcome::Ambiguous(_)),
        "lost receipt must be ambiguous, got {outcome:?}"
    );
    assert_eq!(sent.load(Ordering::SeqCst), 1, "the send happened once");
    assert_eq!(
        ApprovalQueue::new(&db).get(&id).unwrap().status,
        ApprovalStatus::NeedsReview,
        "the approval waits for human reconciliation"
    );
    assert_eq!(ledger_status(&db, "p0-e"), "in_progress");
    // No later path resends: not a second approve, not the recovery
    // path, not the worker settle.
    assert!(matches!(
        service.approve_and_execute(&id, "", false, &now).unwrap(),
        ServiceOutcome::Refused(_)
    ));
    assert!(matches!(
        service.execute_decided(&id, &now).unwrap(),
        ServiceOutcome::Refused(_)
    ));
    assert!(service.settle_task_approved(&task, &now).unwrap().is_empty());
    assert_eq!(sent.load(Ordering::SeqCst), 1, "still exactly one send");
}

#[test]
fn definite_failure_vs_unknown_outcome() {
    let (db, app, _home, now) = setup();
    // Definite refusal: the supplier said no. The approval is a
    // failure, the ledger records it as failed, and a fresh approval
    // for the same payload may retry (nothing was sent).
    let sent = Arc::new(AtomicUsize::new(0));
    let task = make_task(&db, "react", "fixture", &now);
    let refused_id = outside_action(&db, "p0-f1", &now);
    link(&db, &task, &refused_id, &now);
    let rejecting = ApprovalService::with_executor(&app, stub(&sent, is_refused));
    let outcome = rejecting
        .approve_and_execute(&refused_id, "", false, &now)
        .unwrap();
    assert!(
        matches!(outcome, ServiceOutcome::Failed(_)),
        "definite refusal must be a failure, got {outcome:?}"
    );
    assert_eq!(
        ApprovalQueue::new(&db).get(&refused_id).unwrap().status,
        ApprovalStatus::Failed
    );
    assert_eq!(ledger_status(&db, "p0-f1"), "failed");
    let retry_id = outside_action(&db, "p0-f2", &now);
    link(&db, &task, &retry_id, &now);
    let outcome = ApprovalService::with_executor(&app, stub(&sent, succeeds))
    .approve_and_execute(&retry_id, "", false, &now)
    .unwrap();
    assert!(matches!(outcome, ServiceOutcome::Executed(_)), "{outcome:?}");
    assert_eq!(sent.load(Ordering::SeqCst), 2, "one refused attempt + one retry");
    // Unknown outcome: same setup, a different branch — the approval
    // is not a failure and the ledger stays open.
    let unknown_id = outside_action(&db, "p0-f3", &now);
    link(&db, &task, &unknown_id, &now);
    let outcome = ApprovalService::with_executor(&app, stub(&sent, loses_the_receipt))
    .approve_and_execute(&unknown_id, "", false, &now)
    .unwrap();
    assert!(
        matches!(outcome, ServiceOutcome::Ambiguous(_)),
        "unknown outcome must be ambiguous, got {outcome:?}"
    );
    assert_eq!(
        ApprovalQueue::new(&db).get(&unknown_id).unwrap().status,
        ApprovalStatus::NeedsReview
    );
    assert_eq!(ledger_status(&db, "p0-f3"), "in_progress");
    assert_eq!(sent.load(Ordering::SeqCst), 3);
}

#[test]
fn worker_resume_settles_decided_approval() {
    let (db, app, _home, _setup_now) = setup();
    let dir = world_dir();
    let world = World::load(&dir).unwrap();
    let now = parse_rfc3339(&world.persona.now).unwrap();
    let out = TempDir::new().unwrap();
    let opts = |task_id: Option<String>| WorkerOpts {
        task_id,
        kind: Some("meeting-invite".into()),
        lease_ttl_secs: 1,
        now_override: Some(now),
        kill: KillPoint::None,
        router: None,
        router_error: None,
        app: Some(Arc::clone(&app)),
        max_model_calls: None,
    };
    let outbox_mails = || {
        std::fs::read_dir(out.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".eml"))
            .count()
    };
    // First run: the worker blocks on the plan approval (the brief
    // world's write no longer waits under ActNotify, so the settle
    // drill runs on the invite world's still-Draft plan approval).
    let first = run_worker(&db, &dir, out.path(), opts(None)).unwrap();
    assert!(first.blocked.is_some(), "第一轮应在计划审批上暂停");
    assert_eq!(first.steps_done, 0, "计划未批前不执行任何步骤");
    let task_id = first.task_id.clone();
    let plan_id = TaskStore::new(&db)
        .get(&task_id)
        .unwrap()
        .unwrap()
        .plan_id;
    let plan = PlanStore::new(&db).get(&plan_id).unwrap().unwrap();
    let approval_id = latest_plan_approval(&db, &plan).unwrap().unwrap().id;
    assert_eq!(outbox_mails(), 0, "批准前不得有邮件");
    // Crash after decide: the decision is persisted, the execution
    // never ran.
    let status = ApprovalQueue::new(&db)
        .decide(&approval_id, true, "drill: crash after decide", &now)
        .unwrap();
    assert_eq!(status, ApprovalStatus::Approved);
    assert_eq!(outbox_mails(), 0);
    // Second run: the resumed worker settles the decided approval
    // through the shared service before dispatching — the plan is
    // approved, the read steps run, and the worker then blocks on
    // the send approval with no mail yet.
    let second = run_worker(&db, &dir, out.path(), opts(Some(task_id.clone()))).unwrap();
    assert_eq!(second.steps_done, 2, "read-calendar + read-mail 已完成");
    assert!(second.blocked.is_some(), "第二轮应在发送审批上暂停");
    assert_eq!(
        TaskStore::new(&db).get(&task_id).unwrap().unwrap().status,
        TaskStatus::Blocked,
        "resumed worker must reach the send approval (blocked: {:?})",
        second.blocked
    );
    assert_eq!(
        PlanStore::new(&db).get(&plan_id).unwrap().unwrap().status,
        PlanStatus::Executing,
        "the settled plan approval let the run start; the plan is executing, blocked on the send step"
    );
    assert_eq!(
        ApprovalQueue::new(&db).get(&approval_id).unwrap().status,
        ApprovalStatus::Executed
    );
    let send_id = UnitStore::new(&db)
        .get_step(&task_id, "send-invite")
        .unwrap()
        .unwrap()
        .approval_id;
    assert!(!send_id.is_empty(), "send-invite 步骤应已记录审批 id");
    assert_eq!(
        ApprovalQueue::new(&db).get(&send_id).unwrap().status,
        ApprovalStatus::Pending
    );
    assert_eq!(outbox_mails(), 0, "批准发送前不得有邮件");
    let settled = EventLog::new(&db)
        .events_since(&task_id, 0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "approval_settled")
        .count();
    assert_eq!(settled, 1, "one visible settle event for the recovery");
}

/// The worker recovery path names one exact approval too: a proposal
/// revised away or cancelled is never executed through it.
#[test]
fn a_cancelled_proposal_is_refused_by_every_service_path() {
    let (db, app, _home, now) = setup();
    let sent = Arc::new(AtomicUsize::new(0));
    let id = outside_action(&db, "t09-cancelled", &now);
    let q = ApprovalQueue::new(&db);
    assert_eq!(
        q.cancel_proposal(&id, 1, "drill", "", &now).unwrap(),
        hatch_policy::Cancelled::Done
    );
    let service = ApprovalService::with_executor(&app, stub(&sent, succeeds));
    for outcome in [
        service.approve_and_execute(&id, "", false, &now).unwrap(),
        service.execute_decided(&id, &now).unwrap(),
    ] {
        assert!(
            matches!(&outcome, ServiceOutcome::Refused(why) if why.contains("取消")),
            "{outcome:?}"
        );
    }
    let rejected = service.reject(&id, "no", &now).unwrap();
    assert!(rejected.is_err(), "{rejected:?}");
    assert!(q.cancellation_of(&id).unwrap().is_some());
    assert_eq!(sent.load(Ordering::SeqCst), 0);
}
