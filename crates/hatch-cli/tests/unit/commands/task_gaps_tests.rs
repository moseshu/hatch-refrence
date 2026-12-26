//! A task that finished without part of its work says so, and why, in what
//! it delivers and wherever its state is shown. Injected models only.

use super::p1_submit_drill::{setup, sweep_detail, sweep_until};
use super::task_driver_tests::{submit, task, world_dir};
use super::task_gaps::{append_to, of_task, record};
use super::task_resident::ResidentWorker;
use super::task_view::{detail, render_detail};
use hatch_core::time::now;
use hatch_llm::scripted::FnModel;
use hatch_llm::{LlmError, Router};
use hatch_tasks::{
    ChildResult, ChildSpec, DelegationStore, EventLog, TaskStatus, TaskStore,
};
use hatch_workers::RouterFactory;
use serde_json::json;
use std::sync::Arc;

#[test]
fn a_report_made_while_the_model_failed_names_what_it_lacks() {
    let (app, _home) = setup();
    let id = submit(
        &app,
        json!({"goal": "写周报", "kind": "weekly-report", "world": world_dir().to_string_lossy()}),
    );
    let factory: RouterFactory = Arc::new(|| {
        Ok(Router::single(Arc::new(FnModel::new("refusing", |_| {
            Err(LlmError::permanent("HTTP 401: invalid key"))
        }))))
    });
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(
        sweep_until(&app, &mut worker, &id, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(&app, &id)
    );
    let card = detail(&app.db, &id).unwrap();
    assert!(card.gaps.iter().any(|gap| gap.contains("HTTP 401")), "{:?}", card.gaps);
    assert!(render_detail(&card).contains("结果不完整"));
    let file = app.home.join("task-out").join(&id).join("weekly-report-v1.md");
    let report = std::fs::read_to_string(file).unwrap();
    assert!(report.contains("结果不完整") && report.contains("HTTP 401"), "{report}");
    let told: i64 = app
        .db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM notifications WHERE text LIKE '%结果不完整%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(told, 1);
}

#[test]
fn a_step_done_over_drops_its_gaps_and_a_parent_shows_its_childrens() {
    let (app, _home) = setup();
    let (store, log) = (TaskStore::new(&app.db), EventLog::new(&app.db));
    let ds = DelegationStore::new(&app.db);
    let t = now();
    let parent = store.create("delegate-join", "整理资料", "drill", "", 3, None, &t).unwrap().id;
    let child = ds
        .spawn(&parent, "one", ChildSpec::new("react", "读取档案", "drill", 0), &t)
        .unwrap()
        .child_task;
    let lease = store.start(&child, "worker", 600, &t).unwrap().lease().unwrap();
    let begin = |step: &str| log.append_event(&child, &lease, "step_started", step, "", &t).unwrap();
    let lacks = |step: &str, what: &str| {
        record(&app.db, &child, &lease, step, &[what.to_string()], &t).unwrap();
    };
    begin("read");
    lacks("read", "两份档案打不开");
    begin("check");
    lacks("check", "一处数据无法核对");
    begin("read");
    assert_eq!(of_task(&app.db, &child).unwrap(), ["一处数据无法核对"]);

    assert!(of_task(&app.db, &parent).unwrap().is_empty(), "the child is still at work");
    store.finish(&child, Some(&lease), &t).unwrap();
    ds.report_result(&child, &ChildResult::default(), "", &t).unwrap();
    assert_eq!(of_task(&app.db, &parent).unwrap(), ["子任务「读取档案」：一处数据无法核对"]);
    assert_eq!(task(&app, &child).status, TaskStatus::Done);
}

#[test]
fn a_complete_result_is_delivered_unchanged() {
    assert_eq!(append_to("正文".into(), &[]), "正文");
}
