//! T02: which model path a background task takes. A task runs on the
//! server's model, on the offline script it asked for by name, or not
//! at all — never on a stand-in nobody chose. Covers tasks queued
//! before the driver was recorded, and the fixture runs whose side
//! effects must stay on this machine. Injected models only.

use super::approval_service::{ApprovalService, ServiceOutcome};
use super::approval_service_drill_helpers::{email_approval, link, make_task, outbox_files};
use super::p1_submit_drill::{setup, status, sweep_detail, sweep_until, EnvGuard};
use super::task_control::{resume_task, resume_task_with_driver};
use super::task_driver::Driver;
use super::task_instruction::of_task;
use super::task_orchestration::{submit_goal, SubmitRequest};
use super::task_resident::ResidentWorker;
use super::task_run_params::RunParams;
use super::task_run_params_child::inherit_params_for_child;
use crate::app::App;
use hatch_core::time::now;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, LlmError, Router};
use hatch_policy::{ActionClass, ApprovalQueue, ApprovalStatus, NewApproval, SubmitOutcome};
use hatch_tasks::{
    BlockedKind, ChildResult, ChildSpec, DelegationStore, EventLog, Task, TaskStatus, TaskStore,
};
use hatch_workers::RouterFactory;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

const ANSWER: &str = "结论：两种方案都可行，甲方案成本更低。";

pub(super) fn world_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/meeting-brief")
}

/// A stand-in for the configured model that answers in text, plus the
/// number of calls it served.
pub(super) fn answering() -> (RouterFactory, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let factory: RouterFactory = Arc::new(move || {
        let seen = seen.clone();
        Ok(Router::single(Arc::new(FnModel::new("live-stub", move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(ChatResponse::text(ANSWER))
        }))))
    });
    (factory, calls)
}

pub(super) fn submit(app: &Arc<App>, args: Value) -> String {
    let req = SubmitRequest::from_args(&args).unwrap();
    submit_goal(&app.db, &req, &now()).unwrap().task_id
}

/// An observation-driven goal that names no page to open.
pub(super) fn research() -> Value {
    json!({"goal": "比较两种方案的成本，给出结论", "observe": true})
}

pub(super) fn task(app: &Arc<App>, id: &str) -> Task {
    TaskStore::new(&app.db).get(id).unwrap().unwrap()
}

/// Rewrite the stored parameters as a pre-T02 server wrote them.
pub(super) fn forget_driver(app: &Arc<App>, id: &str) {
    let mut params = RunParams::load(&app.db, id).unwrap().unwrap();
    params.driver = None;
    params.save(&app.db, id, &now()).unwrap();
}

pub(super) fn count(app: &Arc<App>, sql: &str) -> i64 {
    app.db.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn new_tasks_record_a_live_driver_and_scripted_needs_a_fixture_world() {
    let world = world_dir();
    let world = world.to_string_lossy();
    let parse = |v: Value| RunParams::from_create_body(&v);
    let brief = parse(json!({"kind": "meeting-brief", "world": world})).unwrap();
    assert_eq!(brief.driver, Some(Driver::Live));
    let offline = parse(json!({"kind": "meeting-brief", "world": world, "driver": "scripted"}));
    assert_eq!(offline.unwrap().driver, Some(Driver::Scripted));
    for refused in [
        json!({"kind": "react", "driver": "scripted"}),
        json!({"kind": "react", "world": world, "driver": "scripted"}),
        json!({"kind": "meeting-brief", "source": "gmail", "gmail_user": "alex@corp.example", "driver": "scripted"}),
        json!({"kind": "react", "driver": "auto"}),
        json!({"kind": "react", "driver": 1}),
    ] {
        assert!(parse(refused.clone()).is_err(), "应拒绝：{refused}");
    }
}

#[test]
fn live_task_without_a_model_waits_visibly_then_continues() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    let mut without = ResidentWorker::with_routers(&app, None);
    assert!(without.sweep_once());
    let held = task(&app, &id);
    assert_eq!(held.status, TaskStatus::Blocked);
    assert_eq!(held.blocked_kind, BlockedKind::Model);
    assert!(held.error.contains("[[models]]"), "原因应可操作：{}", held.error);
    assert!(!app.home.join("task-out").join(&id).join("research-v1.md").exists());
    // Still no model: the held task is left alone, not retried.
    assert!(!without.sweep_once());

    // The server restarts with a model: the same task finishes, with
    // the model's own answer delivered and its usage on record.
    let (factory, calls) = answering();
    let mut with = ResidentWorker::with_routers(&app, Some(factory));
    assert!(
        sweep_until(&app, &mut with, &id, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(&app, &id)
    );
    assert!(calls.load(Ordering::SeqCst) > 0);
    let out = app.home.join("task-out").join(&id).join("research-v1.md");
    assert!(std::fs::read_to_string(out).unwrap().contains(ANSWER));
    assert!(count(&app, "SELECT COUNT(*) FROM usage_log") > 0, "应记录模型用量");
}

#[test]
fn live_fixed_flow_calls_the_configured_model_not_the_script() {
    let (app, _home) = setup();
    let id = submit(
        &app,
        json!({"goal": "准备会议", "kind": "meeting-brief", "world": world_dir().to_string_lossy()}),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let factory: RouterFactory = Arc::new(move || {
        let seen = seen.clone();
        Ok(Router::single(Arc::new(FnModel::new("live-stub", move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            Err(LlmError::permanent("stub refuses"))
        }))))
    });
    ResidentWorker::with_routers(&app, Some(factory)).sweep_once();
    assert!(calls.load(Ordering::SeqCst) > 0, "{}", sweep_detail(&app, &id));
    assert_ne!(status(&app.db, &id), TaskStatus::Done, "模型失败不得由脚本顶替");
}

#[test]
fn plan_with_a_semantic_contract_needs_a_model_and_one_without_does_not() {
    let steps = json!([{"id": "w1", "title": "写文件", "tool": "fs_write",
        "arguments": {"path": "a.txt", "content": "一"}, "expected": "已写入"}]);
    let (app, _home) = setup();
    let graded = submit(
        &app,
        json!({"goal": "写一个文件", "steps": steps.clone(), "acceptance": ["内容通顺"]}),
    );
    ResidentWorker::with_routers(&app, None).sweep_once();
    assert_eq!(task(&app, &graded).blocked_kind, BlockedKind::Model);
    let (factory, _) = answering();
    ResidentWorker::with_routers(&app, Some(factory)).sweep_once();
    assert_eq!(task(&app, &graded).blocked_kind, BlockedKind::Approval);

    let (app, _home) = setup();
    let plain = submit(&app, json!({"goal": "写一个文件", "steps": steps}));
    ResidentWorker::with_routers(&app, None).sweep_once();
    assert_eq!(task(&app, &plain).blocked_kind, BlockedKind::Approval);
}

#[test]
fn mail_flow_without_a_source_is_held_instead_of_reading_an_empty_inbox() {
    let (app, _home) = setup();
    // The path a chat subtask takes: its parent names no source.
    let parent = submit(
        &app,
        json!({"goal": "并行准备", "subtasks": [{"title": "简报", "kind": "meeting-brief"}]}),
    );
    let child = DelegationStore::new(&app.db)
        .list_for_parent(&parent)
        .unwrap()
        .remove(0)
        .child_task;
    let (factory, calls) = answering();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    while worker.sweep_once() {}
    let held = task(&app, &child);
    assert_eq!(held.status, TaskStatus::Blocked, "{}", sweep_detail(&app, &child));
    assert_eq!(held.blocked_kind, BlockedKind::MissingInfo);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn task_queued_before_the_upgrade_waits_for_the_users_choice() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    forget_driver(&app, &id);
    let source = task(&app, &id).source;
    let (factory, calls) = answering();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(worker.sweep_once());
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::Confirm);
    assert!(!worker.sweep_once(), "等待确认的任务不应被再次领取");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "未确认前不得调用真实模型");

    // Resuming is not a decision by itself, and there is no script
    // for this shape.
    assert!(resume_task(&app.db, &id, "", &now()).is_err());
    assert!(resume_task_with_driver(&app.db, &id, "", Some(Driver::Scripted), &now()).is_err());
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::Confirm);

    resume_task_with_driver(&app.db, &id, "", Some(Driver::Live), &now()).unwrap();
    assert!(
        sweep_until(&app, &mut worker, &id, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(&app, &id)
    );
    assert!(calls.load(Ordering::SeqCst) > 0);
    assert_eq!(task(&app, &id).source, source, "原始来源应保留");
    let events = EventLog::new(&app.db).events_since(&id, 0, 1000).unwrap();
    for kind in ["run_held", "driver_confirmed"] {
        assert!(events.iter().any(|e| e.kind == kind), "历史应含 {kind}");
    }
}

#[test]
fn fixture_task_queued_before_the_upgrade_stays_offline() {
    let (app, _home) = setup();
    let id = submit(
        &app,
        json!({"goal": "准备会议", "kind": "meeting-brief", "world": world_dir().to_string_lossy()}),
    );
    forget_driver(&app, &id);
    let (factory, calls) = answering();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(
        sweep_until(&app, &mut worker, &id, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(&app, &id)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "旧夹具任务不得转为真实调用");
}

#[test]
fn driver_cannot_be_changed_on_a_task_that_is_not_held() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    super::task_control::pause_task(&app.db, &id, "", &now()).unwrap();
    assert!(resume_task_with_driver(&app.db, &id, "", Some(Driver::Live), &now()).is_err());
    resume_task(&app.db, &id, "", &now()).unwrap();
    assert_eq!(status(&app.db, &id), TaskStatus::Queued);
}

#[test]
fn resubmitting_after_the_upgrade_finds_the_old_task() {
    let (app, _home) = setup();
    let id = submit(&app, research());
    forget_driver(&app, &id);
    assert_eq!(submit(&app, research()), id);
    let stored = RunParams::load(&app.db, &id).unwrap().unwrap();
    assert_eq!(stored.driver, None, "重复提交不得替用户确认驱动");
    // Different content under the same key is still a conflict.
    let mut keyed = research();
    keyed["idempotency_key"] = json!("k1");
    let first = submit(&app, keyed.clone());
    forget_driver(&app, &first);
    keyed["title"] = json!("另一标题");
    let req = SubmitRequest::from_args(&keyed).unwrap();
    assert!(submit_goal(&app.db, &req, &now()).is_err());
}

#[test]
fn a_child_and_its_rerun_keep_the_parents_driver() {
    let (app, _home) = setup();
    let parent = submit(
        &app,
        json!({"goal": "并行准备", "world": world_dir().to_string_lossy(), "driver": "scripted",
               "subtasks": [{"title": "甲", "kind": "meeting-brief"}]}),
    );
    let ds = DelegationStore::new(&app.db);
    let child = ds.list_for_parent(&parent).unwrap().remove(0);
    let before = RunParams::load(&app.db, &child.child_task).unwrap().unwrap();
    assert_eq!(before.driver, Some(Driver::Scripted));
    ds.report_result(&child.child_task, &ChildResult::default(), "transient", &now())
        .unwrap();
    let rerun = ds.respawn_branch(&parent, &child.step_id, &now()).unwrap();
    assert_ne!(rerun.child_task, child.child_task);
    assert_eq!(
        RunParams::load(&app.db, &rerun.child_task).unwrap(),
        Some(before)
    );
    let asked = |id: &str| of_task(&app.db, id, None).unwrap().unwrap();
    assert!(asked(&child.child_task).starts_with("甲"));
    assert_eq!(asked(&rerun.child_task), asked(&child.child_task));

    // An undecided parent does not decide for its children.
    forget_driver(&app, &parent);
    let late = ds
        .spawn(&parent, "late", ChildSpec::new("react", "乙", "drill", 0), &now())
        .unwrap();
    inherit_params_for_child(&app.db, &parent, &late.child_task, &now()).unwrap();
    let late = RunParams::load(&app.db, &late.child_task).unwrap().unwrap();
    assert_eq!(late.driver, None);
}

/// An app whose configured mail sender is a real account. The helper
/// path does not exist, so a send that escaped would fail, not leave.
pub(super) fn app_with_real_sender() -> (Arc<App>, TempDir) {
    let home = TempDir::new().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[user]\nemail = \"alex@corp.example\"\n[mail]\nsender = \"gmail\"\n",
    )
    .unwrap();
    (Arc::new(App::open(Some(home.path())).unwrap()), home)
}

#[test]
fn fixture_run_mail_lands_in_the_outbox_whatever_sender_is_configured() {
    let _env = EnvGuard::set(&[("HATCH_GWS_CLI", Path::new("/nonexistent/hatch-gws"))]);
    let (app, _home) = app_with_real_sender();
    let t = now();
    let fixture = make_task(&app.db, "meeting-invite", "fixture", &t);
    let id = email_approval(&app.db, "t02-fixture", &t);
    link(&app.db, &fixture, &id, &t);
    let out = ApprovalService::new(&app)
        .approve_and_execute(&id, "", false, &t)
        .unwrap();
    assert!(matches!(out, ServiceOutcome::Executed(_)), "{out:?}");
    assert_eq!(outbox_files(&app), 1);

    // A chat task without a world is a real request: it still uses the
    // configured sender (here broken), not the outbox.
    let real = submit(&app, research());
    let id = email_approval(&app.db, "t02-real", &t);
    link(&app.db, &real, &id, &t);
    let out = ApprovalService::new(&app)
        .approve_and_execute(&id, "", false, &t)
        .unwrap();
    assert!(!matches!(out, ServiceOutcome::Executed(_)), "{out:?}");
    assert_eq!(outbox_files(&app), 1);
}

#[test]
fn fixture_run_cannot_write_a_real_calendar() {
    let _env = EnvGuard::set(&[("HATCH_GWS_CLI", Path::new("/nonexistent/hatch-gws"))]);
    let (app, _home) = setup();
    let t = now();
    let fixture = make_task(&app.db, "plan", "fixture", &t);
    let submitted = ApprovalQueue::new(&app.db)
        .submit(
            &NewApproval {
                turn_id: String::new(),
                idempotency_key: "t02-calendar".into(),
                kind: "create_google_event".into(),
                class: ActionClass::SendMessage,
                title: "日程".into(),
                preview: "日程".into(),
                payload: json!({"title": "评审会", "calendar": "google"}),
                reasons: vec![],
                origin: "drill".into(),
                ttl: chrono::Duration::hours(72),
            },
            &t,
        )
        .unwrap();
    let SubmitOutcome::Created(id) = submitted else {
        panic!("审批应新建");
    };
    link(&app.db, &fixture, &id, &t);
    let out = ApprovalService::new(&app)
        .approve_and_execute(&id, "", false, &t)
        .unwrap();
    assert!(matches!(out, ServiceOutcome::Refused(_)), "{out:?}");
    assert_eq!(
        ApprovalQueue::new(&app.db).get(&id).unwrap().status,
        ApprovalStatus::Invalidated
    );
}
