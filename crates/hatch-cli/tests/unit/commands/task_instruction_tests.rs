//! Whatever flow a task takes, its model is asked what the user wanted.
//! Injected models only.

use super::p1_submit_drill::{setup, sweep_detail, sweep_until};
use super::task_driver_tests::{submit, world_dir};
use super::task_gmail::gmail_world;
use super::task_instruction::{of_brief, of_task};
use super::task_orchestration_tools::format_task_status;
use super::task_recovery_tests::gmail_run;
use super::task_resident::ResidentWorker;
use super::task_run_params::RunParams;
use super::task_source::{gmail, record};
use super::task_subtask_tests::listening;
use crate::app::App;
use hatch_core::time::now;
use hatch_tasks::{DelegationStore, TaskStatus, TaskStore};
use serde_json::{json, Value};
use std::sync::Arc;

/// Run what `args` submits to its end; the task, and what its models were
/// asked.
fn run(app: &Arc<App>, args: Value) -> (String, Vec<String>) {
    let id = submit(app, args);
    let (factory, asked) = listening();
    let mut worker = ResidentWorker::with_routers(app, Some(factory));
    assert!(
        sweep_until(app, &mut worker, &id, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(app, &id)
    );
    let asked = asked.lock().unwrap().clone();
    (id, asked)
}

#[test]
fn every_flow_asks_the_model_for_what_was_submitted() {
    let world = world_dir();
    let world = world.to_string_lossy();
    for (flow, args) in [
        ("简报", json!({"goal": "核对交货日期", "prompt": "仅用合同原文",
                        "kind": "meeting-brief", "world": world})),
        ("观察", json!({"goal": "核对交货日期", "prompt": "仅用合同原文", "observe": true})),
        ("简报子任务", json!({"goal": "核对合同", "prompt": "仅用合同原文", "world": world,
            "subtasks": [{"title": "核对交货日期", "kind": "meeting-brief"}]})),
    ] {
        let (app, _home) = setup();
        let (_, asked) = run(&app, args);
        assert!(
            asked.iter().any(|a| a.contains("核对交货日期") && a.contains("仅用合同原文")),
            "{flow}：{asked:?}"
        );
        assert!(!asked.iter().any(|a| a.contains("明天开会前")), "{flow}：{asked:?}");
    }
}

/// The model here cannot sort a single mail: an agent that looks the parent
/// up must not read "done" alone.
#[test]
fn a_parent_looked_up_by_an_agent_tells_what_its_subtask_lacks() {
    let (app, _home) = setup();
    let (id, _) = run(
        &app,
        json!({"goal": "核对合同", "world": world_dir().to_string_lossy(),
               "subtasks": [{"title": "核对交货日期", "kind": "meeting-brief"}]}),
    );
    let status = format_task_status(&app.db, &id).unwrap();
    assert!(status.contains("结果不完整"), "{status}");
    assert!(status.contains("子任务「核对交货日期」：") && status.contains("分类失败"), "{status}");
}

/// A subtask without a source is run on an account the user names. Naming
/// the account says nothing about what the subtask is for, and neither does
/// an instruction given with it.
#[test]
fn running_a_subtask_on_an_account_keeps_its_objective() {
    let (app, _home) = setup();
    let parent = submit(
        &app,
        json!({"goal": "核对合同", "prompt": "仅用合同原文",
               "subtasks": [{"title": "核对交货日期", "kind": "meeting-brief"}]}),
    );
    let child = DelegationStore::new(&app.db).list_for_parent(&parent).unwrap().remove(0).child_task;
    let before = RunParams::load(&app.db, &child).unwrap().unwrap();
    let mut account = gmail_run("is:unread");
    account.prompt = Some("只列日期".into());
    let world = gmail_world(&account, &now()).unwrap();
    let row = TaskStore::new(&app.db).get(&child).unwrap().unwrap();
    let run_as = gmail(&account.user_email);
    let out = app.home.join("out");
    let after = record(
        &app.db, &row, Some(before.clone()), &run_as, &world, None, Some(&account), &out, &now(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(after.source, "gmail");
    let brief = of_brief(&app.db, &child, after.prompt.as_deref(), "gmail").unwrap().unwrap();
    assert!(brief.starts_with("核对交货日期"), "{brief}");
    for said in ["核对合同", "仅用合同原文", "只列日期"] {
        assert!(brief.contains(said), "缺少「{said}」：{brief}");
    }
}

#[test]
fn a_stock_question_is_asked_only_when_nobody_said_anything() {
    let (app, _home) = setup();
    let db = &app.db;
    let bare = TaskStore::new(db).create("meeting-brief", "x", "drill", "", 3, None, &now()).unwrap().id;
    assert_eq!(of_task(db, &bare, None).unwrap(), None);
    assert_eq!(of_brief(db, &bare, None, "fixture").unwrap(), None);
    assert!(of_brief(db, &bare, None, "gmail").unwrap().unwrap().contains("最近邮件"));
    assert_eq!(of_brief(db, &bare, Some("只列日期"), "gmail").unwrap().as_deref(), Some("只列日期"));

    let world = world_dir();
    let asked = submit(
        &app,
        json!({"goal": "核对合同", "kind": "meeting-brief", "world": world.to_string_lossy(),
               "acceptance": ["列出依据"]}),
    );
    let brief = of_brief(db, &asked, None, "gmail").unwrap().unwrap();
    assert!(brief.starts_with("核对合同") && brief.contains("列出依据"), "{brief}");
    assert!(!brief.contains("最近邮件"), "{brief}");
    // The goal given again as the instruction is not said twice.
    assert_eq!(of_task(db, &asked, Some("核对合同")).unwrap().as_deref(), Some("核对合同"));
    // An instruction that only mentions the goal's words does not state it.
    let limited = of_task(db, &asked, Some("不要核对合同以外的文件")).unwrap().unwrap();
    assert!(limited.starts_with("核对合同\n") && limited.contains("以外的文件"), "{limited}");
}
