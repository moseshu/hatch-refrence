//! Work that needs a tool hatch does not have. Mail and calendars come over
//! MCP and are off by default, so nothing here is built in: a stored task or
//! approval that still counts on them is kept, says why it stands still, and
//! does nothing meanwhile. Injected models only.

use super::approval_service::{ApprovalService, ServiceOutcome};
use super::approval_service_drill_helpers::{approval, email_approval, outbox_files};
use super::chat::setup_turn;
use super::p1_submit_drill::{setup, sweep_detail};
use super::task_driver::{preflight, Supplies};
use super::task_driver_tests::{answering, count, submit, task, world_dir};
use super::task_orchestration::{submit_goal, SubmitRequest};
use super::task_resident::ResidentWorker;
use super::task_run_params::RunParams;
use crate::app::App;
use hatch_core::time::now;
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_tasks::{BlockedKind, ExecStatus, StepSpec, TaskStatus, TaskStore, UnitStore};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;

const WITH_MODEL: Supplies<'static> = Supplies { router: true, router_error: None, fixture_world: false };

/// A task as a version that read the account itself left it.
fn over_an_account(app: &Arc<App>, kind: &str) -> String {
    let id = submit(
        app,
        json!({"goal": "整理最近的决定", "kind": kind, "world": world_dir().to_string_lossy()}),
    );
    let mut params = RunParams::load(&app.db, &id).unwrap().unwrap();
    params.source = "gmail".into();
    params.world = None;
    params.gmail_user = Some("alex@corp.example".into());
    params.update(&app.db, &id, &now()).unwrap();
    let store = TaskStore::new(&app.db);
    store.set_source(&id, "gmail", &now()).unwrap();
    store.set_run_identity(&id, "gmail:alex@corp.example", &now()).unwrap();
    id
}

#[test]
fn a_task_over_an_account_is_kept_and_does_nothing() {
    for kind in ["meeting-brief", "meeting-invite", "weekly-report", "react"] {
        let (app, _home) = setup();
        let id = over_an_account(&app, kind);
        let before = RunParams::load(&app.db, &id).unwrap();
        let (factory, calls) = answering();
        let mut worker = ResidentWorker::with_routers(&app, Some(factory));
        while worker.sweep_once() {}
        let held = task(&app, &id);
        assert_eq!(held.status, TaskStatus::Blocked, "{kind}：{}", sweep_detail(&app, &id));
        assert_eq!(held.blocked_kind, BlockedKind::MissingInfo, "{kind}");
        assert!(held.error.contains("MCP"), "{kind}：{}", held.error);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{kind}");
        assert_eq!(count(&app, "SELECT COUNT(*) FROM approvals"), 0, "{kind}");
        assert_eq!(RunParams::load(&app.db, &id).unwrap(), before, "{kind}");
        assert_eq!(held.run_identity, "gmail:alex@corp.example", "{kind}");
    }
}

/// What such a task had read is on record, so one with only its result left
/// to write is not stopped.
#[test]
fn a_task_that_has_read_what_it_needs_goes_on() {
    let (app, _home) = setup();
    let id = over_an_account(&app, "meeting-brief");
    let held = || preflight(&app.db, &task(&app, &id), None, WITH_MODEL).unwrap();
    assert!(held().is_some());
    let units = UnitStore::new(&app.db);
    let lease = TaskStore::new(&app.db).start(&id, "worker", 60, &now()).unwrap().lease().unwrap();
    let step = StepSpec {
        step_id: "gather".into(),
        title: "整理".into(),
        tool: "agent.turn".into(),
        arguments: json!({}),
        expected: String::new(),
    };
    units.ensure_steps(&id, &lease, &[step], &now()).unwrap();
    units.complete_step(&id, &lease, "gather", ExecStatus::Done, "简报", &now()).unwrap();
    assert_eq!(held(), None);
}

/// A plan names its tools. One that is missing stops it before anything runs,
/// whichever tool that is; a step that is done no longer needs its own.
#[test]
fn a_plan_waits_for_the_tool_a_step_still_needs() {
    let (app, _home) = setup();
    let id = submit(
        &app,
        json!({"goal": "写好说明并登记", "steps": [
            {"id": "note", "title": "写说明", "tool": "fs_write",
             "arguments": {"path": "note.txt", "content": "一切正常"}, "expected": "已写入"},
            {"id": "file", "title": "登记", "tool": "ledger_append",
             "arguments": {"text": "一切正常"}, "expected": "已登记"}]}),
    );
    let mut worker = ResidentWorker::with_routers(&app, None);
    assert!(worker.sweep_once());
    let held = task(&app, &id);
    assert_eq!(held.blocked_kind, BlockedKind::Connection, "{}", sweep_detail(&app, &id));
    assert!(held.error.contains("登记") && held.error.contains("ledger_append"), "{}", held.error);
    assert!(!worker.sweep_once(), "等待期间不得空转");
    assert!(!app.home.join("task-out").join(&id).join("note.txt").exists());

    let done = "UPDATE plan_steps SET status = 'done' WHERE plan_id = ?1 AND tool = 'ledger_append'";
    app.db.conn().execute(done, [&held.plan_id]).unwrap();
    assert_eq!(preflight(&app.db, &held, None, WITH_MODEL).unwrap(), None);
}

/// Decided on in an earlier version, never carried out: refused before the
/// decision is used up, whatever the action is.
#[test]
fn an_approval_nothing_can_carry_out_stays_open() {
    let (app, _home) = setup();
    let service = ApprovalService::new(&app);
    let queue = ApprovalQueue::new(&app.db);
    let mail = email_approval(&app.db, "t14a-mail", &now());
    let event = approval(&app.db, "t14a-event", "create_event", json!({"title": "评审会"}), &now());
    for id in [&mail, &event] {
        let refused = service.approve_and_execute(id, "", false, &now()).unwrap();
        assert!(matches!(&refused, ServiceOutcome::Refused(why) if why.contains("MCP")), "{refused:?}");
        assert_eq!(queue.get(id).unwrap().status, ApprovalStatus::Pending);
        service.reject(id, "", &now()).unwrap().unwrap();
        assert_eq!(queue.get(id).unwrap().status, ApprovalStatus::Rejected);
    }
    assert_eq!(outbox_files(&app), 0);
}

#[test]
fn a_new_task_cannot_be_put_on_an_account() {
    let (app, _home) = setup();
    for kind in ["react", "meeting-brief"] {
        let args = json!({"goal": "整理最近的决定", "kind": kind, "source": "gmail"});
        let refused = SubmitRequest::from_args(&args).and_then(|req| submit_goal(&app.db, &req, &now()));
        let why = refused.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(why.contains("MCP"), "{kind}：{why}");
    }
    assert_eq!(count(&app, "SELECT COUNT(*) FROM tasks"), 0);
}

/// A fresh home has no account tools at all: not in a chat, not among what
/// can be carried out.
#[test]
fn a_fresh_home_offers_no_account_tools() {
    let (app, _home) = setup();
    let turn = setup_turn(&app, None).unwrap();
    for tool in ["mail_search", "propose_email", "calendar_list", "calendar_free_slots", "propose_event"] {
        assert!(turn.tools.get(tool).is_none(), "{tool}");
    }
    let server = app.executors().unwrap();
    for kind in ["send_email", "create_event", "create_google_event"] {
        assert!(server.get(kind).is_none(), "{kind}");
    }
}
