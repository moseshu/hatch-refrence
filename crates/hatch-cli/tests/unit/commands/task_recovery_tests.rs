//! T02 follow-up: a real model makes a run long and fallible. These
//! tests cover a run that outlives the watchdog's patience, one that
//! ends in an error, tasks that waited on an approval before the
//! upgrade, a task given another source, pausing, resubmitting, and a
//! refused resume. Injected models only; nothing leaves the machine.

use super::approval_service_drill_helpers::{email_approval, link};
use super::p1_submit_drill::{approve_pending, setup, status, sweep_detail};
use super::approval_service::ApprovalService;
use super::task_control::{pause_task, resume_task_with_budget, resume_task_with_driver};
use super::task_driver::{is_fixture_run, Driver};
use super::task_driver_tests::{answering, count, forget_driver, research, submit, task, world_dir};
use super::task_heartbeat::{interval, Heartbeat};
use super::task_resident::ResidentWorker;
use super::task_gmail::{gmail_world, GmailInviteArgs, GmailRun};
use super::task_run_failure::{block_for_human, next_for, settle_failed_run, Next};
use super::task_replan::replan_task;
use super::task_run_params::RunParams;
use super::task_run_params_gmail::GmailFlags;
use super::task_source::{check_change, fixture, gmail, record, server};
use super::task_worker::{run_worker, WorkerOpts};
use crate::app::App;
use hatch_core::time::now;
use hatch_core::Error;
use hatch_eval::World;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, LlmError, Router, ToolCall};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_tasks::{
    BlockedKind, DelegationStore, EventLog, ExecStatus, TaskApprovals, TaskRunParams, TaskStatus,
    TaskStore, UnitStore,
};
use hatch_workers::RouterFactory;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn failing(err: LlmError) -> RouterFactory {
    Arc::new(move || {
        let err = err.clone();
        Ok(Router::single(Arc::new(FnModel::new("failing", move |_| Err(err.clone())))))
    })
}

/// A plan with one local write and a natural-language acceptance item,
/// so finishing it takes a model.
fn graded_plan() -> serde_json::Value {
    json!({
        "goal": "写一个文件",
        "steps": [{"id": "w1", "title": "写文件", "tool": "fs_write",
            "arguments": {"path": "a.txt", "content": "一"}, "expected": "已写入"}],
        "acceptance": ["内容通顺"],
    })
}

/// A chat subtask that needs mail while its parent names no source.
fn sourceless_child(app: &Arc<App>, kind: &str) -> String {
    let parent = submit(
        app,
        json!({"goal": "并行准备", "subtasks": [{"title": "子任务", "kind": kind}]}),
    );
    DelegationStore::new(&app.db)
        .list_for_parent(&parent)
        .unwrap()
        .remove(0)
        .child_task
}

// ---- a long run -------------------------------------------------------

#[test]
fn heartbeat_beats_in_real_time_until_dropped() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let store = TaskStore::new(&app.db);
    let claimed_at = now() - chrono::Duration::seconds(600);
    let lease = store.start(&id, "worker", 60, &claimed_at).unwrap().lease().unwrap();
    let beat = Heartbeat::start(&app.db, &id, &lease, Duration::from_millis(20));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while task(&app, &id).last_heartbeat == hatch_core::time::to_rfc3339(&claimed_at) {
        assert!(std::time::Instant::now() < deadline, "应有心跳");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(store.reconcile(&now(), 300).unwrap().revived, 0);
    drop(beat);
    let last = task(&app, &id).last_heartbeat;
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(task(&app, &id).last_heartbeat, last, "结束后不应再有心跳");
}

#[test]
fn heartbeat_interval_fits_the_lease_and_the_watchdog() {
    assert_eq!(interval(300, 300), Duration::from_secs(30));
    assert_eq!(interval(300, 40), Duration::from_secs(10));
    assert_eq!(interval(1, 300), Duration::from_secs(1));
}

#[test]
fn a_model_call_longer_than_the_watchdog_patience_is_not_a_dead_task() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let mut params = RunParams::load(&app.db, &id).unwrap().unwrap();
    params.lease_ttl_secs = 4;
    params.save(&app.db, &id, &now()).unwrap();
    let db = app.db.clone();
    let revived = Arc::new(AtomicU64::new(0));
    let seen = revived.clone();
    let factory: RouterFactory = Arc::new(move || {
        let (db, seen) = (db.clone(), seen.clone());
        Ok(Router::single(Arc::new(FnModel::new("slow", move |_| {
            std::thread::sleep(Duration::from_secs(5));
            let report = TaskStore::new(&db).reconcile(&now(), 4).unwrap();
            seen.fetch_add(report.revived as u64, Ordering::SeqCst);
            Ok(ChatResponse::text("结论：可行。"))
        }))))
    });
    ResidentWorker::with_routers(&app, Some(factory)).sweep_once();
    assert_eq!(revived.load(Ordering::SeqCst), 0, "运行中的任务被误判失联");
    assert_eq!(status(&app.db, &id), TaskStatus::Done, "{}", sweep_detail(&app, &id));
    assert_eq!(task(&app, &id).retries, 0);
}

// ---- a run that ends in an error --------------------------------------

#[test]
fn a_rejected_model_call_fails_the_task_at_once_with_the_real_reason() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let factory = failing(LlmError::permanent("HTTP 401: key expired"));
    ResidentWorker::with_routers(&app, Some(factory)).sweep_once();
    let failed = task(&app, &id);
    assert_eq!(failed.status, TaskStatus::Failed, "{}", sweep_detail(&app, &id));
    assert!(failed.error.contains("HTTP 401"), "{}", failed.error);
    let gather = UnitStore::new(&app.db).get_step(&id, "gather").unwrap().unwrap();
    assert_eq!(gather.status, ExecStatus::Failed);
    let events = EventLog::new(&app.db).events_since(&id, 0, 1000).unwrap();
    assert!(events.iter().any(|e| e.kind == "run_failed" && e.detail.contains("HTTP 401")));
}

#[test]
fn errors_are_retried_failed_or_left_to_a_human_by_what_they_mean() {
    let model = |e: LlmError| Error::from(e);
    assert_eq!(next_for(&model(LlmError::transient("timeout"))), Next::Retry);
    assert_eq!(next_for(&Error::Storage("locked".into())), Next::Retry);
    assert_eq!(next_for(&model(LlmError::permanent("bad key"))), Next::Fail);
    assert_eq!(next_for(&Error::Cancelled("超过上限".into())), Next::Fail);
    assert_eq!(next_for(&Error::UnknownOutcome("no receipt".into())), Next::Human);
    assert_eq!(next_for(&Error::PartiallyApplied("one of two".into())), Next::Human);
}

#[test]
fn a_passing_failure_waits_and_the_last_retry_fails() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let store = TaskStore::new(&app.db);
    let err = Error::from(LlmError::transient("HTTP 503"));
    let mut lease = store.start(&id, "worker", 60, &now()).unwrap().lease().unwrap();
    for _ in 0..task(&app, &id).max_retries {
        settle_failed_run(&app.db, &id, &lease, &err, &chrono_tz::UTC, &now());
        let waiting = task(&app, &id);
        assert_eq!(waiting.status, TaskStatus::Waiting);
        assert!(waiting.error.contains("HTTP 503"), "{}", waiting.error);
        lease = store.retry(&id, "worker", 60, &now()).unwrap().lease().unwrap();
    }
    settle_failed_run(&app.db, &id, &lease, &err, &chrono_tz::UTC, &now());
    assert_eq!(status(&app.db, &id), TaskStatus::Failed);
}

#[test]
fn settling_leaves_a_paused_task_alone() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let store = TaskStore::new(&app.db);
    let lease = store.start(&id, "worker", 60, &now()).unwrap().lease().unwrap();
    pause_task(&app.db, &id, "", &now()).unwrap();
    let err = Error::from(LlmError::permanent("late"));
    settle_failed_run(&app.db, &id, &lease, &err, &chrono_tz::UTC, &now());
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::Paused);
}

#[test]
fn a_broken_model_configuration_is_named_in_the_hold() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let factory: RouterFactory =
        Arc::new(|| Err(Error::Config("route names unknown model alpha".into())));
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(worker.sweep_once());
    let held = task(&app, &id);
    assert_eq!(held.blocked_kind, BlockedKind::Model);
    assert!(held.error.contains("unknown model alpha"), "{}", held.error);
    assert!(!worker.sweep_once());
}

#[test]
fn calls_of_a_failed_run_count_against_the_budget() {
    let (app, _home) = setup();
    // One recorded decision batch before the failure, and none.
    for tool_first in [true, false] {
        let id = submit(
            &app,
            json!({"goal": format!("比较方案 {tool_first}"), "observe": true, "max_model_calls": 1}),
        );
        let calls = Arc::new(AtomicU64::new(0));
        let seen = calls.clone();
        let factory: RouterFactory = Arc::new(move || {
            let seen = seen.clone();
            let model = FnModel::new("flaky", move |_| {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 && tool_first {
                    return Ok(ChatResponse::calls(vec![ToolCall {
                        id: "c-1".into(),
                        name: "calendar_list".into(),
                        arguments: json!({"days": 1}),
                    }]));
                }
                Err(LlmError::transient("HTTP 503"))
            });
            Ok(Router::single(Arc::new(model)).with_backoff(Duration::ZERO))
        });
        assert!(ResidentWorker::with_routers(&app, Some(factory.clone())).sweep_once());
        let made = calls.load(Ordering::SeqCst);
        assert_eq!(made, 1, "工具循环和重试都不得超出预算");
        let recorded = UnitStore::new(&app.db).total_model_calls(&id).unwrap();
        assert_eq!(recorded, made, "失败的运行也要如实记账");
        let waiting = task(&app, &id);
        assert_eq!(waiting.status, TaskStatus::Waiting, "{}", waiting.error);
        assert!(waiting.error.contains("resume"), "应说明怎么继续：{}", waiting.error);
        assert_eq!(notices(&app, &id, "budget"), 1);
        // A fresh worker has no backoff: only the budget stops it.
        assert!(!ResidentWorker::with_routers(&app, Some(factory.clone())).sweep_once());
        assert_eq!(calls.load(Ordering::SeqCst), made);

        // The user raises the budget: a chat task needs no mail source
        // for that, and its submission still finds it.
        let raise = |max| resume_task_with_budget(&app.db, &id, "", max, &now());
        assert!(raise(made).is_err(), "新预算须大于已用次数");
        assert_eq!(status(&app.db, &id), TaskStatus::Waiting);
        raise(made + 1).unwrap();
        assert!(raise(made + 2).is_err(), "已在排队，没有用完预算");
        assert!(ResidentWorker::with_routers(&app, Some(factory)).sweep_once());
        assert_eq!(calls.load(Ordering::SeqCst), made + 1);
        assert_eq!(task(&app, &id).max_model_calls, made + 1);
        let again = json!({"goal": format!("比较方案 {tool_first}"), "observe": true, "max_model_calls": 1});
        assert_eq!(submit(&app, again), id);
        TaskStore::new(&app.db).cancel(&id, "", &now()).unwrap();
    }
}

#[test]
fn a_run_that_answers_without_tools_records_its_calls() {
    let (app, _home) = setup();
    // The budget is spent by the answer; writing it out needs no model.
    let id = submit(
        &app,
        json!({"goal": "比较两种方案的成本，给出结论", "observe": true, "max_model_calls": 1}),
    );
    let (factory, calls) = answering();
    assert!(ResidentWorker::with_routers(&app, Some(factory)).sweep_once());
    assert_eq!(status(&app.db, &id), TaskStatus::Done, "{}", sweep_detail(&app, &id));
    let made = calls.load(Ordering::SeqCst) as u64;
    assert!(made > 0);
    assert_eq!(UnitStore::new(&app.db).total_model_calls(&id).unwrap(), made);
}

// ---- stopped for a human ----------------------------------------------

/// Notifications of one kind about a task.
fn notices(app: &Arc<App>, id: &str, kind: &str) -> i64 {
    count(
        app,
        &format!("SELECT COUNT(*) FROM notifications WHERE task_id = '{id}' AND kind = '{kind}'"),
    )
}

#[test]
fn a_task_stopped_for_a_human_continues_once_the_user_resumes_it() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let store = TaskStore::new(&app.db);
    let (factory, calls) = answering();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    for stops in 1..=2 {
        let lease = store.start(&id, "worker", 60, &now()).unwrap().lease().unwrap();
        block_for_human(&app.db, &id, &lease, "审批已被拒绝", &chrono_tz::UTC, &now()).unwrap();
        let stopped = task(&app, &id);
        assert_eq!(stopped.blocked_kind, BlockedKind::MissingInfo);
        assert!(stopped.error.contains("hatch task resume"), "{}", stopped.error);
        assert_eq!(notices(&app, &id, "blocked"), stops, "再次停下也要通知");
        assert!(!worker.sweep_once(), "用户处理前不得自动继续");
        resume_task_with_driver(&app.db, &id, "", None, &now()).unwrap();
        assert_eq!(status(&app.db, &id), TaskStatus::Queued);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(worker.sweep_once());
    assert_eq!(status(&app.db, &id), TaskStatus::Done, "{}", sweep_detail(&app, &id));
}

/// The step's approval that still waits for a decision, if any.
fn pending_for(app: &Arc<App>, id: &str, step: &str) -> Option<String> {
    TaskApprovals::new(&app.db)
        .for_task(id)
        .unwrap()
        .into_iter()
        .filter(|l| l.step_id == step)
        .map(|l| l.approval_id)
        .find(|a| {
            ApprovalQueue::new(&app.db).get(a).unwrap().status == ApprovalStatus::Pending
        })
}

/// A mail whose approval ended without running stays unsent whatever the
/// user resumes; redoing the step in a new plan version asks again.
fn a_step_with_an_ended_approval_is_redone(name: &str, end: impl Fn(&Arc<App>, &str)) {
    let (app, _home) = setup();
    let id = submit(
        &app,
        json!({"goal": format!("发一封邮件（{name}）"), "steps": [{
            "id": "mail", "title": "发邮件", "tool": "propose_email",
            "arguments": {"to": ["alex@corp.example"], "subject": "进度", "body": "一切正常"},
            "expected": "已发送"}]}),
    );
    let mut worker = ResidentWorker::with_routers(&app, None);
    assert!(worker.sweep_once());
    approve_pending(&app, &id);
    assert!(worker.sweep_once());
    let first = pending_for(&app, &id, "mail").expect("邮件应等待审批");
    assert!(!worker.sweep_once());

    end(&app, &first);
    assert!(worker.sweep_once(), "{name}：结果应被处理");
    let stopped = task(&app, &id);
    assert_eq!(stopped.blocked_kind, BlockedKind::MissingInfo, "{name}：{}", stopped.error);
    assert!(stopped.error.contains("hatch task replan"), "{}", stopped.error);
    assert!(!worker.sweep_once(), "{name}：不得空转");

    let resume = || resume_task_with_driver(&app.db, &id, "", None, &now());
    let refused = resume().unwrap_err().to_string();
    assert!(refused.contains("--steps mail"), "{refused}");
    assert_eq!(status(&app.db, &id), TaskStatus::Blocked);

    let steps = ["mail".to_string()];
    replan_task(&app.db, &id, stopped.plan_version, &steps, "重新申请", "cli", &now()).unwrap();
    resume().unwrap();
    assert!(worker.sweep_once());
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::Approval, "新版计划要重新批准");
    approve_pending(&app, &id);
    assert!(worker.sweep_once());
    let second = pending_for(&app, &id, "mail").expect("应重新申请发送");
    assert_ne!(second, first);
}

#[test]
fn a_rejected_step_is_redone_through_a_replan() {
    a_step_with_an_ended_approval_is_redone("拒绝", |app, approval| {
        ApprovalService::new(app).reject(approval, "先不发", &now()).unwrap().unwrap();
    });
}

/// Nobody opened the approval list, so the row still says pending when
/// the deadline has passed.
#[test]
fn an_expired_step_is_redone_through_a_replan() {
    a_step_with_an_ended_approval_is_redone("过期", |app, approval| {
        app.db
            .conn()
            .execute(
                "UPDATE approvals SET expires_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
                [approval],
            )
            .unwrap();
    });
}

#[test]
fn an_unknown_outcome_is_settled_before_the_task_resumes() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let approval = email_approval(&app.db, "t02-unknown", &now());
    link(&app.db, &id, &approval, &now());
    let queue = ApprovalQueue::new(&app.db);
    queue.decide(&approval, true, "drill", &now()).unwrap();
    queue.mark_needs_review(&approval, "没有回执", &now()).unwrap();
    let lease = TaskStore::new(&app.db)
        .start(&id, "worker", 60, &now())
        .unwrap()
        .lease()
        .unwrap();
    let err = Error::UnknownOutcome("没有回执".into());
    settle_failed_run(&app.db, &id, &lease, &err, &chrono_tz::UTC, &now());
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::MissingInfo);

    let resume = || resume_task_with_driver(&app.db, &id, "", None, &now());
    let refused = resume().unwrap_err().to_string();
    assert!(refused.contains(&format!("settle {approval} applied|not-applied")), "{refused}");
    assert_eq!(status(&app.db, &id), TaskStatus::Blocked);
    hatch_plan::reconcile::reconcile(&app.db, &approval, None, false, "未发出", &now()).unwrap();
    resume().unwrap();
    assert_eq!(status(&app.db, &id), TaskStatus::Queued);
}

#[test]
fn a_task_held_again_for_the_same_reason_is_announced_again() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let mut worker = ResidentWorker::with_routers(&app, None);
    assert!(worker.sweep_once());
    assert!(!worker.sweep_once());
    assert_eq!(notices(&app, &id, "held"), 1, "等待期间不重复通知");
    resume_task_with_driver(&app.db, &id, "", None, &now()).unwrap();
    assert!(worker.sweep_once());
    assert_eq!(notices(&app, &id, "held"), 2);
}

#[test]
fn only_a_task_with_a_mail_source_is_told_to_run_by_hand() {
    let (app, _home) = setup();
    let chat = submit(&app, research());
    let brief = submit(
        &app,
        json!({"goal": "准备会议", "kind": "meeting-brief", "world": world_dir().to_string_lossy()}),
    );
    let mut worker = ResidentWorker::with_routers(&app, None);
    while worker.sweep_once() {}
    for (id, by_hand) in [(chat, false), (brief, true)] {
        let held = task(&app, &id);
        assert_eq!(held.blocked_kind, BlockedKind::Model);
        assert_eq!(held.error.contains("--live"), by_hand, "{}", held.error);
    }
}

// ---- approvals and pauses ---------------------------------------------

#[test]
fn a_plan_approved_after_the_upgrade_asks_for_the_driver_then_finishes_its_step() {
    let (app, _home) = setup();
    let id = submit(&app, graded_plan());
    let (factory, calls) = answering();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(worker.sweep_once());
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::Approval);
    assert!(!worker.sweep_once(), "审批未决定时不应领取");
    // The row as an old server left it, and the user's approval.
    forget_driver(&app, &id);
    approve_pending(&app, &id);
    assert!(worker.sweep_once(), "批准后不得无声卡住");
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::Confirm);
    assert!(!worker.sweep_once());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    resume_task_with_driver(&app.db, &id, "", Some(Driver::Live), &now()).unwrap();
    assert!(worker.sweep_once());
    approve_pending(&app, &id);
    let written = app.home.join("task-out").join(&id).join("a.txt");
    assert!(written.exists(), "{}", sweep_detail(&app, &id));
}

#[test]
fn an_old_approval_does_not_undo_a_pause() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let approval = email_approval(&app.db, "t02-pause", &now());
    link(&app.db, &id, &approval, &now());
    ApprovalQueue::new(&app.db)
        .decide(&approval, false, "drill", &now())
        .unwrap();
    pause_task(&app.db, &id, "", &now()).unwrap();
    let (factory, calls) = answering();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(!worker.sweep_once(), "暂停的任务不应被领取");
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::Paused);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

// ---- another source ---------------------------------------------------

#[test]
fn a_held_task_run_on_a_fixture_world_becomes_a_fixture_run() {
    let (app, _home) = setup();
    let id = sourceless_child(&app, "meeting-invite");
    let (factory, _) = answering();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    while worker.sweep_once() {}
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::MissingInfo);
    assert_eq!(task(&app, &id).source, "", "挂起时不应记录来源");

    let out = app.home.join("invite-out");
    let opts = WorkerOpts {
        task_id: Some(id.clone()),
        app: Some(app.clone()),
        ..Default::default()
    };
    run_worker(&app.db, &world_dir(), &out, opts).unwrap();
    let after = task(&app, &id);
    assert_eq!(after.blocked_kind, BlockedKind::Approval, "{}", sweep_detail(&app, &id));
    assert_eq!(after.source, "fixture");
    assert!(is_fixture_run(&app.db, &after).unwrap(), "夹具运行的邮件不得外发");
    let params = RunParams::load(&app.db, &id).unwrap().unwrap();
    assert!(params.world.is_some());
    assert_eq!(params.out_dir, Some(out));
    let events = EventLog::new(&app.db).events_since(&id, 0, 1000).unwrap();
    assert!(
        events.iter().any(|e| e.kind == "source_changed" && e.detail.contains("outbox")),
        "改用夹具世界应留下提示"
    );
}

#[test]
fn a_task_given_a_gmail_account_records_it_and_keeps_its_submission_hash() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let hash = |app: &Arc<App>| TaskRunParams::new(&app.db).get(&id).unwrap().unwrap().payload_hash;
    let before = hash(&app);
    let world = World::load(&world_dir()).unwrap();
    let row = task(&app, &id);
    let params = RunParams::load(&app.db, &id).unwrap();
    let run = gmail(&world.persona.email);
    check_change(&app.db, &row, params.as_ref(), &run, &now()).unwrap();
    record(&app.db, &row, params, &run, &world, None, None, &app.home.join("out"), &now()).unwrap();
    assert_eq!(task(&app, &id).source, "gmail");
    assert_eq!(task(&app, &id).run_identity, format!("gmail:{}", world.persona.email));
    let stored = RunParams::load(&app.db, &id).unwrap().unwrap();
    assert_eq!(stored.source, "gmail");
    assert_eq!(stored.gmail_user, Some(world.persona.email));
    assert_eq!(hash(&app), before);
    assert_eq!(submit(&app, research()), id, "重复提交仍应找到原任务");
}

pub(super) fn gmail_run(query: &str) -> GmailRun {
    GmailRun {
        user_email: "alex@corp.example".into(),
        user_name: "Alex".into(),
        timezone: "Europe/Berlin".into(),
        query: query.into(),
        max: 5,
        title: "本次运行".into(),
        prompt: Some("只列出截止日期".into()),
        invite: Some(GmailInviteArgs {
            event_title: "评审会".into(),
            event_start: "2026-11-04 10:00".into(),
            location: String::new(),
            attendee_name: "Alex".into(),
            attendee_email: "alex@corp.example".into(),
            topics: String::new(),
            create_event: true,
            calendar: "local".into(),
        }),
    }
}

#[test]
fn a_gmail_run_leaves_its_scope_for_the_next_run() {
    let (app, _home) = setup();
    let out = app.home.join("out");
    let follow = |id: &str, run: &GmailRun| {
        let row = task(&app, id);
        let params = RunParams::load(&app.db, id).unwrap();
        let world = gmail_world(run, &now()).unwrap();
        let run_as = gmail(&run.user_email);
        record(&app.db, &row, params, &run_as, &world, None, Some(run), &out, &now()).unwrap();
        RunParams::load(&app.db, id).unwrap().unwrap()
    };
    let brief = sourceless_child(&app, "meeting-brief");
    let before = RunParams::load(&app.db, &brief).unwrap().unwrap();
    let stored = follow(&brief, &gmail_run("from:alex@corp.example"));
    assert_eq!(stored.gmail_user.as_deref(), Some("alex@corp.example"));
    let next = stored.to_gmail_run().unwrap();
    assert_eq!(next.query, "from:alex@corp.example");
    assert_eq!((next.max, next.prompt.as_deref()), (5, Some("只列出截止日期")));
    assert_eq!((next.user_name.as_str(), next.timezone.as_str()), ("Alex", "Europe/Berlin"));
    assert!(next.invite.is_some_and(|i| i.create_event && i.event_title == "评审会"));
    assert_eq!(stored.title, before.title, "标题属于任务，不随运行改变");

    // Already on Gmail: another scope is followed, and invite arguments
    // that were not given again stay.
    let mut other = gmail_run("label:project");
    other.invite = None;
    let stored = follow(&brief, &other);
    assert_eq!(stored.gmail_query, "label:project");
    assert!(stored.invite.is_some());

    // For a chat task the stored prompt is its goal, not an instruction
    // about mail.
    let chat = submit(&app, research());
    let goal = RunParams::load(&app.db, &chat).unwrap().unwrap().prompt;
    assert_eq!(follow(&chat, &gmail_run("is:starred")).prompt, goal);
}

#[test]
fn flags_left_out_of_a_rerun_keep_what_the_task_recorded() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let mut stored = RunParams::load(&app.db, &id).unwrap().unwrap();
    // Nothing recorded for Gmail yet: the defaults, never the chat goal.
    let fresh = GmailFlags::default().or_recorded(Some(&stored));
    assert_eq!((fresh.query.as_str(), fresh.max), ("is:unread", 10));
    assert_eq!((fresh.user, fresh.prompt), (None, None));

    stored.source = "gmail".into();
    stored.follow_gmail_run(&gmail_run("label:project"));
    let kept = GmailFlags::default().or_recorded(Some(&stored));
    assert_eq!((kept.query.as_str(), kept.max), ("label:project", 5));
    assert_eq!(kept.timezone, "Europe/Berlin");
    assert_eq!(kept.name.as_deref(), Some("Alex"));
    let given = GmailFlags {
        query: Some("is:unread".into()),
        user: Some("sam@corp.example".into()),
        ..Default::default()
    }
    .or_recorded(Some(&stored));
    assert_eq!(given.query, "is:unread", "明确给出的值优先，即使等于默认值");
    assert_eq!(given.max, 5);
    assert_eq!(given.name, None, "换账号后不沿用原账号的姓名");
}

#[test]
fn the_source_cannot_change_under_an_open_approval() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let approval = email_approval(&app.db, "t02-source", &now());
    link(&app.db, &id, &approval, &now());
    let row = task(&app, &id);
    let params = RunParams::load(&app.db, &id).unwrap();
    let refused = |run| check_change(&app.db, &row, params.as_ref(), &run, &now()).is_err();
    assert!(refused(gmail("alex@corp.example")));
    assert!(refused(fixture(&world_dir())));
    assert!(!refused(server()), "沿用原来源不受影响");
    ApprovalQueue::new(&app.db)
        .decide(&approval, false, "drill", &now())
        .unwrap();
    assert!(!refused(gmail("alex@corp.example")));
}

#[test]
fn a_scripted_task_cannot_be_pointed_at_a_real_account() {
    let (app, _home) = setup();
    let id = submit(
        &app,
        json!({"goal": "准备会议", "kind": "meeting-brief", "driver": "scripted",
               "world": world_dir().to_string_lossy()}),
    );
    let params = RunParams::load(&app.db, &id).unwrap();
    let row = task(&app, &id);
    let run = gmail("alex@corp.example");
    assert!(check_change(&app.db, &row, params.as_ref(), &run, &now()).is_err());
}

// ---- resubmitting and resuming ----------------------------------------

#[test]
fn resubmitting_leaves_the_plan_and_the_subtasks_untouched() {
    let (app, _home) = setup();
    let id = submit(&app, graded_plan());
    let plan_id = task(&app, &id).plan_id;
    assert_eq!(submit(&app, graded_plan()), id);
    assert_eq!(task(&app, &id).plan_id, plan_id);
    assert_eq!(count(&app, "SELECT COUNT(*) FROM plans"), 1);

    let fan_out = json!({"goal": "并行准备", "subtasks": [
        {"title": "甲", "kind": "react"}, {"title": "乙", "kind": "react"}]});
    let parent = submit(&app, fan_out.clone());
    assert_eq!(submit(&app, fan_out), parent);
    let children = DelegationStore::new(&app.db).list_for_parent(&parent).unwrap();
    assert_eq!(children.len(), 2);
}

#[test]
fn a_refused_resume_changes_nothing() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    forget_driver(&app, &id);
    let (factory, _) = answering();
    ResidentWorker::with_routers(&app, Some(factory)).sweep_once();
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::Confirm);
    TaskStore::new(&app.db).cancel(&id, "不需要了", &now()).unwrap();
    assert!(resume_task_with_driver(&app.db, &id, "", Some(Driver::Live), &now()).is_err());
    assert_eq!(status(&app.db, &id), TaskStatus::Cancelled);
    assert_eq!(RunParams::load(&app.db, &id).unwrap().unwrap().driver, None);
    let events = EventLog::new(&app.db).events_since(&id, 0, 1000).unwrap();
    assert!(!events.iter().any(|e| e.kind == "driver_confirmed"));
}
