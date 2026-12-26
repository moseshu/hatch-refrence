//! What makes two submissions the same task: everything the user asked
//! for, not only the goal and the run parameters.

use super::p1_submit_drill::setup;
use super::task_control::resume_task_with_driver;
use super::task_driver::Driver;
use super::task_driver_tests::{answering, forget_driver, research, submit, task};
use super::task_orchestration::{submit_goal, SubmitRequest};
use super::task_resident::ResidentWorker;
use hatch_core::time::now;
use hatch_tasks::{BlockedKind, TaskRunParams, TaskStore};
use serde_json::{json, Value};

fn plan(content: &str, acceptance: &str) -> Value {
    json!({
        "goal": "写一个文件",
        "steps": [{"id": "w1", "title": "写文件", "tool": "fs_write",
            "arguments": {"path": "a.txt", "content": content}, "expected": "已写入"}],
        "acceptance": [acceptance],
    })
}

fn branches(title: &str, budget: u64) -> Value {
    json!({"goal": "并行准备",
           "subtasks": [{"title": title, "kind": "meeting-brief", "budget": budget}]})
}

#[test]
fn the_same_goal_with_other_work_is_another_task() {
    for (first, others) in [
        (plan("一", "内容通顺"), [plan("二", "内容通顺"), plan("一", "不超过十个字")]),
        (branches("甲", 5), [branches("乙", 5), branches("甲", 6)]),
    ] {
        let (app, _home) = setup();
        let id = submit(&app, first.clone());
        assert_eq!(submit(&app, first.clone()), id, "相同内容是同一任务");
        for other in &others {
            assert_ne!(submit(&app, other.clone()), id, "{other}");
        }

        // Under a key of the user's own, other work is a conflict and
        // leaves nothing behind.
        let keyed = |mut args: Value| {
            args["idempotency_key"] = json!("k1");
            args
        };
        let id = submit(&app, keyed(first.clone()));
        assert_eq!(submit(&app, keyed(first)), id);
        let tasks = || TaskStore::new(&app.db).list(None, 100).unwrap().len();
        let before = tasks();
        for other in others {
            let req = SubmitRequest::from_args(&keyed(other)).unwrap();
            let refused = submit_goal(&app.db, &req, &now()).unwrap_err().to_string();
            assert!(refused.contains(&id), "{refused}");
        }
        assert_eq!(tasks(), before);
    }
}

#[test]
fn choosing_the_driver_keeps_the_submission() {
    let (app, _home) = setup();
    let mut goal = research();
    goal["idempotency_key"] = json!("k1");
    let id = submit(&app, goal.clone());
    forget_driver(&app, &id);
    let hash = || TaskRunParams::new(&app.db).get(&id).unwrap().unwrap().payload_hash;
    let before = hash();
    let (factory, _) = answering();
    assert!(ResidentWorker::with_routers(&app, Some(factory)).sweep_once());
    assert_eq!(task(&app, &id).blocked_kind, BlockedKind::Confirm);
    resume_task_with_driver(&app.db, &id, "", Some(Driver::Live), &now()).unwrap();
    assert_eq!(hash(), before);
    assert_eq!(submit(&app, goal), id);
}

/// A task that lost what the user asked for must not be reported as
/// submitted.
#[test]
fn a_submission_that_cannot_be_stored_whole_is_not_stored() {
    for (table, event) in [("task_context", "INSERT"), ("tasks", "UPDATE OF max_model_calls")] {
        let (app, _home) = setup();
        let args = json!({"goal": "核对合同交货日期", "prompt": "仅用合同原文", "observe": true,
                          "acceptance": ["列出依据"], "max_model_calls": 5});
        app.db
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER broken BEFORE {event} ON {table} BEGIN SELECT RAISE(ABORT, 'disk'); END;"
            ))
            .unwrap();
        let req = SubmitRequest::from_args(&args).unwrap();
        assert!(submit_goal(&app.db, &req, &now()).is_err(), "{table}");
        assert!(TaskStore::new(&app.db).list(None, 100).unwrap().is_empty(), "{table}");

        // Nothing is left in the way of submitting it again.
        app.db.conn().execute_batch("DROP TRIGGER broken").unwrap();
        submit(&app, args);
    }
}
