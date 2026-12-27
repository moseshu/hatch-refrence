//! What a task's own model turn asks for belongs to the task: from the
//! tool call to the user's decision it is held to the task's plan
//! version, its cancellation and the world it runs on. Injected models
//! only.

use super::approval_service::{ApprovalService, ServiceOutcome};
use super::approval_service_drill_helpers::outbox_files;
use super::p1_submit_drill::{setup, sweep_detail};
use super::task_control::cancel_task;
use super::task_driver_tests::{answering, count, submit, task, world_dir};
use super::task_resident::ResidentWorker;
use super::task_run_params::RunParams;
use super::task_source::{fixture, record};
use super::task_worker::{run_worker, KillPoint, WorkerOpts};
use crate::app::App;
use hatch_core::time::now;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, LlmError, Router, ToolCall};
use hatch_policy::{Approval, ApprovalQueue, ApprovalStatus};
use hatch_tasks::{TaskApprovals, TaskStatus};
use hatch_workers::RouterFactory;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A model that proposes one mail, then fails `failures` times, then
/// answers.
fn mailing(failures: usize) -> RouterFactory {
    let calls = Arc::new(AtomicUsize::new(0));
    Arc::new(move || {
        let calls = calls.clone();
        let model = FnModel::new("mailing", move |_| match calls.fetch_add(1, Ordering::SeqCst) {
            0 => Ok(ChatResponse::calls(vec![ToolCall {
                id: "c-mail".into(),
                name: "propose_email".into(),
                arguments: json!({"to": ["sam@corp.example"], "subject": "方案", "body": "甲方案成本更低。"}),
            }])),
            n if n <= failures => Err(LlmError::transient("HTTP 503")),
            _ => Ok(ChatResponse::text("结论：甲方案成本更低。")),
        });
        Ok(Router::single(Arc::new(model)).with_backoff(Duration::ZERO))
    })
}

fn fixture_goal() -> serde_json::Value {
    json!({"goal": "比较两种方案的成本，把结论发给 sam@corp.example", "observe": true,
           "world": world_dir().to_string_lossy()})
}

/// The one mail the task's turn asked for.
fn proposed_mail(app: &Arc<App>) -> Approval {
    let id: String = app
        .db
        .conn()
        .query_row("SELECT id FROM approvals WHERE kind = 'send_email'", [], |r| r.get(0))
        .unwrap();
    ApprovalQueue::new(&app.db).get(&id).unwrap()
}

#[test]
fn a_mail_the_model_proposes_in_a_fixture_run_stays_on_this_machine() {
    let (app, _home) = setup();
    let id = submit(&app, fixture_goal());
    assert!(ResidentWorker::with_routers(&app, Some(mailing(0))).sweep_once());

    let mail = proposed_mail(&app);
    assert_eq!(mail.status, ApprovalStatus::Pending, "{}", sweep_detail(&app, &id));
    let links = TaskApprovals::new(&app.db).for_task(&id).unwrap();
    let link = links.iter().find(|l| l.approval_id == mail.id).expect("审批应绑定任务");
    assert_eq!((link.step_id.as_str(), link.plan_version), ("gather", task(&app, &id).plan_version));
    // The user decides in their own time; the task went on without it.
    assert_eq!(task(&app, &id).status, TaskStatus::Done, "{}", sweep_detail(&app, &id));

    let out = ApprovalService::new(&app)
        .approve_and_execute(&mail.id, "", false, &now())
        .unwrap();
    assert!(matches!(out, ServiceOutcome::Executed(_)), "{out:?}");
    assert_eq!(outbox_files(&app), 1);
}

/// The task's turn asked for a mail and then broke off.
fn interrupted() -> (Arc<App>, tempfile::TempDir, String, Approval) {
    let (app, home) = setup();
    let id = submit(&app, fixture_goal());
    assert!(ResidentWorker::with_routers(&app, Some(mailing(99))).sweep_once());
    assert_eq!(task(&app, &id).status, TaskStatus::Waiting, "{}", sweep_detail(&app, &id));
    let mail = proposed_mail(&app);
    assert_eq!(mail.status, ApprovalStatus::Pending);
    (app, home, id, mail)
}

#[test]
fn cancelling_the_task_withdraws_what_its_turn_asked_for() {
    let (app, _home, id, mail) = interrupted();
    cancel_task(&app.db, &id, "", &now()).unwrap();
    let status = ApprovalQueue::new(&app.db).get(&mail.id).unwrap().status;
    assert_eq!(status, ApprovalStatus::Invalidated);
    let out = ApprovalService::new(&app).approve_and_execute(&mail.id, "", false, &now());
    assert!(!matches!(out, Ok(ServiceOutcome::Executed(_))), "{out:?}");
    assert_eq!(outbox_files(&app), 0);
}

#[test]
fn a_newer_plan_voids_what_an_earlier_turn_asked_for() {
    let (app, _home, id, mail) = interrupted();
    app.db
        .conn()
        .execute("UPDATE tasks SET plan_version = plan_version + 1 WHERE id = ?1", [&id])
        .unwrap();
    let out = ApprovalService::new(&app)
        .approve_and_execute(&mail.id, "", false, &now())
        .unwrap();
    assert!(matches!(out, ServiceOutcome::Refused(_)), "{out:?}");
    assert_eq!(outbox_files(&app), 0);
}

/// The server stopped between the user's yes and the send: the worker
/// carries the decision out when it takes the task up again.
#[test]
fn an_approved_mail_is_carried_out_by_the_recovering_task() {
    let (app, _home, id, mail) = interrupted();
    ApprovalQueue::new(&app.db)
        .decide(&mail.id, true, "drill", &now())
        .unwrap();
    let (factory, _) = answering();
    assert!(ResidentWorker::with_routers(&app, Some(factory)).sweep_once());
    assert_eq!(outbox_files(&app), 1, "{}", sweep_detail(&app, &id));
    let status = ApprovalQueue::new(&app.db).get(&mail.id).unwrap().status;
    assert_eq!(status, ApprovalStatus::Executed);
}

/// The model decided on a mail over a fixture world and the process died
/// before the call ran, so there is no approval yet. The decision still
/// belongs to that world: no run may carry it over to another one.
#[test]
fn a_decision_not_carried_out_yet_keeps_the_task_on_its_source() {
    let (app, _home) = setup();
    let id = submit(&app, fixture_goal());
    let factory = mailing(0);
    let router = Arc::new(factory().unwrap());
    let out = app.home.join("out");
    let opts = |kill| WorkerOpts {
        task_id: Some(id.clone()),
        app: Some(app.clone()),
        router: Some(router.clone()),
        kill,
        ..Default::default()
    };
    assert!(run_worker(&app.db, &world_dir(), &out, opts(KillPoint::AfterDecision)).is_err());
    let mails = || count(&app, "SELECT COUNT(*) FROM approvals WHERE kind = 'send_email'");
    assert_eq!(mails(), 0);
    app.db
        .conn()
        .execute("UPDATE tasks SET lease_expires_at = '2020-01-01T00:00:00Z' WHERE id = ?1", [&id])
        .unwrap();

    // The same world somewhere else is another one.
    let other = tempfile::tempdir().unwrap();
    for file in std::fs::read_dir(world_dir()).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), other.path().join(file.file_name())).unwrap();
    }
    let refused = run_worker(&app.db, other.path(), &out, opts(KillPoint::None)).unwrap_err();
    assert!(refused.to_string().contains("尚未完成"), "{refused}");
    // Nor by a run that had passed the check before the decision was made.
    let row = task(&app, &id);
    let params = RunParams::load(&app.db, &id).unwrap();
    let run_as = fixture(other.path());
    let late = record(&app.db, &row, params.clone(), &run_as, Some(other.path()), &out, &now());
    assert!(late.is_err());
    assert_eq!(task(&app, &id).run_identity, fixture(&world_dir()).to_string());
    assert_eq!(RunParams::load(&app.db, &id).unwrap(), params);

    // On its own source it goes on, and the mail stays on this machine.
    run_worker(&app.db, &world_dir(), &out, opts(KillPoint::None)).unwrap();
    assert_eq!(mails(), 1, "{}", sweep_detail(&app, &id));
    let done = ApprovalService::new(&app)
        .approve_and_execute(&proposed_mail(&app).id, "", false, &now())
        .unwrap();
    assert!(matches!(done, ServiceOutcome::Executed(_)), "{done:?}");
    assert_eq!(outbox_files(&app), 1);
}
