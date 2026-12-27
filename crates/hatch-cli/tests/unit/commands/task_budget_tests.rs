//! A task's model-call budget holds for every call it makes: inside a
//! tool loop, a retry or a triage batch, and for a subtask by its own
//! number, not its parent's. Injected models only.

use super::p1_submit_drill::{setup, sweep_detail};
use super::task_control::{cancel_task, pause_task, resume_task, resume_task_with_budget};
use super::task_driver_tests::{answering, count, research, submit, task, world_dir};
use super::task_resident::ResidentWorker;
use super::task_run_params::RunParams;
use super::task_view::{detail, render_detail};
use super::task_worker::{run_worker, KillPoint, WorkerOpts};
use hatch_core::time::now;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, LlmError, Router, ToolCall};
use hatch_tasks::{DelegationStore, EventLog, TaskStatus, UnitStore};
use hatch_workers::RouterFactory;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A model that keeps reading for `reads` calls before it answers.
fn reading(reads: u64) -> (RouterFactory, Arc<AtomicU64>) {
    let calls = Arc::new(AtomicU64::new(0));
    let seen = calls.clone();
    let factory: RouterFactory = Arc::new(move || {
        let seen = seen.clone();
        Ok(Router::single(Arc::new(FnModel::new("reading", move |_| {
            let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(if n > reads {
                ChatResponse::text("结论：甲方案成本更低。")
            } else {
                ChatResponse::calls(vec![ToolCall {
                    id: format!("c-{n}"),
                    name: "calendar_list".into(),
                    arguments: json!({"days": n}),
                }])
            })
        }))))
    });
    (factory, calls)
}

#[test]
fn a_tool_loop_stops_at_the_last_call_and_goes_on_with_a_larger_budget() {
    let (app, _home) = setup();
    let mut goal = research();
    goal["max_model_calls"] = json!(1);
    let id = submit(&app, goal);
    let (factory, calls) = reading(3);
    let sweep = || ResidentWorker::with_routers(&app, Some(factory.clone())).sweep_once();
    let recorded = || UnitStore::new(&app.db).total_model_calls(&id).unwrap();

    for budget in [1, 3] {
        if budget > 1 {
            resume_task_with_budget(&app.db, &id, "", budget, &now()).unwrap();
        }
        assert!(sweep());
        assert_eq!(calls.load(Ordering::SeqCst), budget, "{}", sweep_detail(&app, &id));
        assert_eq!(recorded(), budget);
        assert_eq!(task(&app, &id).status, TaskStatus::Waiting);
        assert_eq!(detail(&app.db, &id).unwrap().waiting_reason, "budget");
        assert!(!sweep(), "预算用完后不得自动继续");
    }
    let events = EventLog::new(&app.db).events_since(&id, 0, 1000).unwrap();
    assert!(events.iter().any(|e| e.kind == "budget_exceeded"));

    // What the first runs read is on record: the last one only answers.
    resume_task_with_budget(&app.db, &id, "", 20, &now()).unwrap();
    assert!(sweep());
    assert_eq!(task(&app, &id).status, TaskStatus::Done, "{}", sweep_detail(&app, &id));
    assert!(recorded() <= 20);
}

/// The process dies once the first decision is on record: the call that
/// made it is spent, and what it decided is not asked for again.
#[test]
fn a_crash_gives_no_model_call_back() {
    let (app, _home) = setup();
    let mut goal = research();
    goal["max_model_calls"] = json!(1);
    goal["world"] = json!(world_dir().to_string_lossy());
    let id = submit(&app, goal);
    let (factory, calls) = reading(1);
    let made = || calls.load(Ordering::SeqCst);
    let recorded = || UnitStore::new(&app.db).total_model_calls(&id).unwrap();
    let run = |kill| {
        let opts = WorkerOpts {
            task_id: Some(id.clone()),
            app: Some(app.clone()),
            router: Some(Arc::new(factory().unwrap())),
            kill,
            ..Default::default()
        };
        run_worker(&app.db, &world_dir(), &app.home.join("out"), opts)
    };
    assert!(run(KillPoint::AfterDecision).is_err());
    assert_eq!((made(), recorded()), (1, 1));

    app.db
        .conn()
        .execute("UPDATE tasks SET lease_expires_at = '2020-01-01T00:00:00Z' WHERE id = ?1", [&id])
        .unwrap();
    assert!(run(KillPoint::None).unwrap().budget_stopped);
    assert_eq!((made(), recorded()), (1, 1), "恢复后不得重新获得已用的额度");
    assert_eq!(task(&app, &id).status, TaskStatus::Waiting, "{}", sweep_detail(&app, &id));

    resume_task_with_budget(&app.db, &id, "", 20, &now()).unwrap();
    assert!(ResidentWorker::with_routers(&app, Some(factory)).sweep_once());
    assert_eq!(task(&app, &id).status, TaskStatus::Done, "{}", sweep_detail(&app, &id));
    assert_eq!(recorded(), made(), "每次调用只记一次");
}

#[test]
fn a_mail_flow_does_not_finish_on_a_spent_budget() {
    let (app, _home) = setup();
    let id = submit(
        &app,
        json!({"goal": "准备会议", "kind": "meeting-brief", "max_model_calls": 1,
               "world": world_dir().to_string_lossy()}),
    );
    let (factory, calls) = answering();
    assert!(ResidentWorker::with_routers(&app, Some(factory)).sweep_once());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(task(&app, &id).status, TaskStatus::Waiting, "{}", sweep_detail(&app, &id));
}

#[test]
fn a_subtask_keeps_its_own_budget() {
    let (app, _home) = setup();
    let parent = submit(
        &app,
        json!({"goal": "并行准备", "max_model_calls": 42, "world": world_dir().to_string_lossy(),
               "subtasks": [{"title": "甲", "kind": "meeting-brief", "budget": 1}]}),
    );
    let child = DelegationStore::new(&app.db)
        .list_for_parent(&parent)
        .unwrap()
        .remove(0)
        .child_task;
    assert_eq!(task(&app, &parent).max_model_calls, 42);
    let budgets = || {
        let params = RunParams::load(&app.db, &child).unwrap().unwrap();
        (params.max_model_calls, task(&app, &child).max_model_calls)
    };
    assert_eq!(budgets(), (1, 1));
    let (factory, calls) = answering();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    while worker.sweep_once() {}
    assert_eq!(budgets(), (1, 1), "运行后也不得换成父任务的预算");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "{}", sweep_detail(&app, &child));
}

#[test]
fn a_budget_given_to_one_run_is_the_tasks_from_then_on() {
    let (app, _home) = setup();
    let goal = json!({"goal": "准备会议", "kind": "meeting-brief", "max_model_calls": 1,
                      "world": world_dir().to_string_lossy()});
    let id = submit(&app, goal.clone());
    // No model is configured: the run is held, the budget is still set.
    let opts = WorkerOpts {
        task_id: Some(id.clone()),
        app: Some(app.clone()),
        max_model_calls: Some(7),
        ..Default::default()
    };
    run_worker(&app.db, &world_dir(), &app.home.join("out"), opts).unwrap();
    assert_eq!(task(&app, &id).max_model_calls, 7);
    assert_eq!(RunParams::load(&app.db, &id).unwrap().unwrap().max_model_calls, 7);
    assert_eq!(submit(&app, goal), id, "重复提交仍应找到原任务");
}

/// The user stops the task while its second model call is under way, and
/// that call fails in a way worth a retry: the retry is not made.
#[test]
fn a_task_the_user_stopped_makes_no_further_model_call() {
    for pause in [false, true] {
        let (app, _home) = setup();
        let id = submit(&app, research());
        let calls = Arc::new(AtomicU64::new(0));
        let (at, seen, task_id) = (app.clone(), calls.clone(), id.clone());
        let factory: RouterFactory = Arc::new(move || {
            let (app, seen, id) = (at.clone(), seen.clone(), task_id.clone());
            let model = FnModel::new("stopped", move |_| match seen.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(ChatResponse::calls(vec![ToolCall {
                    id: "c-1".into(),
                    name: "calendar_list".into(),
                    arguments: json!({"days": 1}),
                }])),
                1 => {
                    let stop = if pause { pause_task } else { cancel_task };
                    stop(&app.db, &id, "", &now()).unwrap();
                    Err(LlmError::transient("HTTP 503"))
                }
                _ => Ok(ChatResponse::text("结论：甲方案成本更低。")),
            });
            Ok(Router::single(Arc::new(model)).with_backoff(Duration::ZERO))
        });
        let made = || calls.load(Ordering::SeqCst);
        let recorded = || UnitStore::new(&app.db).total_model_calls(&id).unwrap();
        let sweep = || ResidentWorker::with_routers(&app, Some(factory.clone())).sweep_once();
        assert!(sweep());
        assert_eq!((made(), recorded()), (2, 2), "{}", sweep_detail(&app, &id));
        let stopped = if pause { TaskStatus::Blocked } else { TaskStatus::Cancelled };
        assert_eq!(task(&app, &id).status, stopped);
        assert!(!sweep(), "停下的任务不得自动继续");

        // A pause is only a pause.
        if pause {
            resume_task(&app.db, &id, "", &now()).unwrap();
            assert!(sweep());
            assert_eq!(task(&app, &id).status, TaskStatus::Done, "{}", sweep_detail(&app, &id));
            assert_eq!(recorded(), made(), "每次调用只记一次");
        }
    }
}

/// The budget is for calls to a model. The offline script makes none: what
/// it answered is shown apart and holds nothing up.
#[test]
fn an_offline_run_uses_none_of_the_budget() {
    for kind in ["meeting-brief", "weekly-report"] {
        let (app, _home) = setup();
        let id = submit(
            &app,
            json!({"goal": "准备会议", "kind": kind, "max_model_calls": 1, "driver": "scripted",
                   "world": world_dir().to_string_lossy()}),
        );
        let (factory, calls) = answering();
        assert!(ResidentWorker::with_routers(&app, Some(factory)).sweep_once());
        assert_eq!(task(&app, &id).status, TaskStatus::Done, "{}", sweep_detail(&app, &id));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{kind}");
        assert_eq!(count(&app, "SELECT COUNT(*) FROM usage_log"), 0, "{kind}");

        let detail = detail(&app.db, &id).unwrap();
        assert_eq!((detail.model_calls, detail.max_model_calls), (0, 1), "{kind}");
        assert!(detail.simulated_calls > 1, "{kind}");
        let shown = render_detail(&detail);
        assert!(shown.contains("模型调用：0 次"), "{shown}");
        assert!(
            shown.contains(&format!("离线模拟调用：{} 次", detail.simulated_calls)),
            "{shown}"
        );
    }
}
