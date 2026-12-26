//! What a subtask's model is actually asked: its own objective, with what
//! holds for the whole task. Injected models only.

use super::p1_submit_drill::{setup, sweep_detail, sweep_until};
use super::task_control::cancel_task;
use super::task_delegate::{
    consume_task, delegate_task, report_child_if_delegated, run_join,
};
use super::task_delegation_drill_helpers::step_status;
use super::task_driver_tests::{research, submit};
use super::task_gaps;
use super::task_instruction::of_task;
use super::task_resident::ResidentWorker;
use super::task_run_params::RunParams;
use hatch_core::time::now;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, Role, Router};
use hatch_tasks::{
    BlockedKind, ChildResult, DelegationStatus, DelegationStore, EventLog, ExecStatus, Lease,
    StepSpec, TaskContextStore, TaskStatus, TaskStore, UnitStore,
};
use hatch_workers::RouterFactory;
use serde_json::json;
use std::sync::{Arc, Mutex};

const COST: &str = "分析甲方案的成本";
const RISK: &str = "分析乙方案的风险";

/// A model that answers in text, and what the user side of each request to
/// it said.
pub(super) fn listening() -> (RouterFactory, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = asked.clone();
    let factory: RouterFactory = Arc::new(move || {
        let seen = seen.clone();
        Ok(Router::single(Arc::new(FnModel::new("listening", move |req| {
            let user: Vec<String> = req
                .messages
                .iter()
                .filter(|m| m.role == Role::User)
                .map(|m| m.text_content())
                .collect();
            seen.lock().unwrap().push(user.join("\n"));
            Ok(ChatResponse::text("结论：可行。"))
        }))))
    });
    (factory, asked)
}

#[test]
fn each_subtask_is_asked_its_own_question_under_the_shared_rules() {
    let (app, _home) = setup();
    let parent = submit(
        &app,
        json!({"goal": "研究两种方案", "prompt": "仅使用给定的材料", "acceptance": ["列出依据"],
               "subtasks": [{"title": COST, "kind": "react"}, {"title": RISK, "kind": "react"}]}),
    );
    let (factory, asked) = listening();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(
        sweep_until(&app, &mut worker, &parent, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(&app, &parent)
    );
    let asked = asked.lock().unwrap();
    for (own, other) in [(COST, RISK), (RISK, COST)] {
        let request = asked
            .iter()
            .find(|text| text.contains(own))
            .unwrap_or_else(|| panic!("没有请求包含「{own}」：{asked:?}"));
        assert!(!request.contains(other), "{request}");
        for shared in ["研究两种方案", "仅使用给定的材料", "列出依据"] {
            assert!(request.contains(shared), "缺少「{shared}」：{request}");
        }
    }
}

/// A subtask of a subtask still knows what the whole is for.
#[test]
fn a_nested_subtask_keeps_its_own_question_and_the_shared_rules() {
    let (app, _home) = setup();
    let parent = submit(
        &app,
        json!({"goal": "研究两种方案", "prompt": "仅使用给定的材料",
               "subtasks": [{"title": COST, "kind": "react"}]}),
    );
    let child_of = |id: &str| {
        DelegationStore::new(&app.db).list_for_parent(id).unwrap().remove(0).child_task
    };
    let child = child_of(&parent);
    delegate_task(&app.db, &child, "detail", "react", "核对甲方案的报价", 0, &now()).unwrap();
    let prompt = of_task(&app.db, &child_of(&child), None).unwrap().unwrap();
    assert!(prompt.starts_with("核对甲方案的报价"), "{prompt}");
    for shared in [COST, "研究两种方案", "仅使用给定的材料"] {
        assert!(prompt.contains(shared), "缺少「{shared}」：{prompt}");
    }
}

/// Delegating a step again finds the subtask it has, as it is now.
#[test]
fn delegating_a_step_again_leaves_its_subtask_alone() {
    let (app, _home) = setup();
    let parent = submit(&app, research());
    let delegate = |title: &str| {
        delegate_task(&app.db, &parent, "one", "react", title, 3, &now()).unwrap();
        let children = DelegationStore::new(&app.db).list_for_parent(&parent).unwrap();
        assert_eq!(children.len(), 1);
        children[0].child_task.clone()
    };
    let child = delegate(COST);
    let mut params = RunParams::load(&app.db, &child).unwrap().unwrap();
    let goal = || of_task(&app.db, &child, None).unwrap().unwrap();
    assert!(goal().starts_with(COST));
    assert_eq!(params.max_model_calls, 3);
    // The user gave it more to spend since.
    params.max_model_calls = 9;
    params.update(&app.db, &child, &now()).unwrap();

    assert_eq!(delegate(RISK), child);
    assert!(goal().starts_with(COST));
    assert_eq!(RunParams::load(&app.db, &child).unwrap(), Some(params));
}

/// Whatever the first subtask of a step failed of, the one delegated in its
/// place answers for the step now.
#[test]
fn settling_an_old_failure_leaves_its_replacement_alone() {
    for failure in ["transient", "permanent", "needs_human"] {
        let (app, _home) = setup();
        let parent = submit(&app, research());
        let ds = DelegationStore::new(&app.db);
        let contexts = TaskContextStore::new(&app.db);
        let delegate = |title: &str| {
            delegate_task(&app.db, &parent, "one", "react", title, 3, &now()).unwrap();
            ds.live_for_step(&parent, "one").unwrap().unwrap().child_task
        };
        let old = delegate(COST);
        ds.report_result(&old, &ChildResult::default(), failure, &now()).unwrap();
        let new = delegate(RISK);
        assert_ne!(new, old);
        let working = contexts.add_fact(&new, "新报价已取得", &now()).unwrap();
        let params = RunParams::load(&app.db, &new).unwrap();
        let of_parent = contexts.load(&parent).unwrap();

        let report = ds.handle_failed(&parent, None, &now()).unwrap();
        assert!(
            report.respawned.is_empty()
                && report.failed_branches.is_empty()
                && report.blocked_reason.is_none(),
            "{failure}：{report:?}"
        );
        assert_eq!(contexts.load(&new).unwrap(), Some(working), "{failure}");
        assert_eq!(RunParams::load(&app.db, &new).unwrap(), params, "{failure}");
        assert_eq!(contexts.load(&parent).unwrap(), of_parent, "{failure}");
        let status = |id: &str| ds.get_by_child(id).unwrap().unwrap().status;
        assert_eq!(status(&old), DelegationStatus::Superseded, "{failure}");
        assert_eq!(status(&new), DelegationStatus::Delegated, "{failure}");
    }
}

/// When the replacement fails too, it is the replacement that is run again.
#[test]
fn a_step_that_failed_twice_reruns_what_was_asked_last() {
    let (app, _home) = setup();
    let parent = submit(&app, research());
    let ds = DelegationStore::new(&app.db);
    let at = now();
    for title in [COST, RISK] {
        delegate_task(&app.db, &parent, "one", "react", title, 3, &at).unwrap();
        let child = ds.live_for_step(&parent, "one").unwrap().unwrap().child_task;
        ds.report_result(&child, &ChildResult::default(), "transient", &at).unwrap();
    }
    let report = ds.handle_failed(&parent, None, &at).unwrap();
    assert_eq!(report.respawned.len(), 1);
    let goal = of_task(&app.db, &report.respawned[0], None).unwrap().unwrap();
    assert!(goal.starts_with(RISK), "{goal}");
}

/// The user drops one subtask: the parent neither waits for it nor keeps the
/// worker from the other one, and its result says what is missing. `early`:
/// the parent already ran once while the other subtask was still out.
#[test]
fn a_dropped_subtask_holds_up_nothing_and_is_reported_missing() {
    for early in [false, true] {
        let (app, _home) = setup();
        let parent = submit(
            &app,
            json!({"goal": "研究两种方案",
                   "subtasks": [{"title": COST, "kind": "react"}, {"title": RISK, "kind": "react"}]}),
        );
        let ds = DelegationStore::new(&app.db);
        let dropped = ds.live_for_step(&parent, "sub-1").unwrap().unwrap().child_task;
        cancel_task(&app.db, &dropped, "不需要了", &now()).unwrap();
        if early {
            let store = TaskStore::new(&app.db);
            let lease = store.start(&parent, "cli", 600, &now()).unwrap().lease().unwrap();
            let waits = run_join(&app.db, &parent, &lease, &now()).unwrap().blocked.unwrap();
            store.block(&parent, Some(&lease), BlockedKind::Children, &waits, &now()).unwrap();
        }
        let (factory, asked) = listening();
        let mut worker = ResidentWorker::with_routers(&app, Some(factory));
        assert!(
            sweep_until(&app, &mut worker, &parent, TaskStatus::Done, 30_000),
            "early={early}：{}",
            sweep_detail(&app, &parent)
        );
        assert!(asked.lock().unwrap().iter().any(|text| text.contains(RISK)));
        let gaps = task_gaps::of_task(&app.db, &parent).unwrap();
        assert_eq!(gaps, [format!("子任务「{COST}」：没有完成：不需要了")], "early={early}");
    }
}

/// A failure already noted on the parent is no longer missing once its step
/// is delegated again.
#[test]
fn delegating_a_failed_step_again_reopens_it() {
    let (app, _home) = setup();
    let parent = submit(&app, research());
    let ds = DelegationStore::new(&app.db);
    let lease = TaskStore::new(&app.db)
        .start(&parent, "drill", 600, &now())
        .unwrap()
        .lease()
        .unwrap();
    let noted = || TaskContextStore::new(&app.db).load(&parent).unwrap().unwrap().open_items.len();
    for step in ["one", "two"] {
        delegate_task(&app.db, &parent, step, "react", COST, 3, &now()).unwrap();
        let child = ds.live_for_step(&parent, step).unwrap().unwrap().child_task;
        ds.report_result(&child, &ChildResult::default(), "permanent", &now()).unwrap();
    }
    ds.handle_failed(&parent, Some(&lease), &now()).unwrap();
    assert_eq!((noted(), step_status(&app.db, &parent, "one").as_str()), (2, "failed"));

    delegate_task(&app.db, &parent, "one", "react", RISK, 3, &now()).unwrap();
    assert_eq!((noted(), step_status(&app.db, &parent, "one").as_str()), (1, "pending"));
    assert_eq!(step_status(&app.db, &parent, "two"), "failed");
}

/// What the task's own step failed of is not wiped, nor the step opened to
/// run again, by a subtask delegated under its name.
#[test]
fn delegating_under_the_name_of_an_own_failed_step_keeps_its_failure() {
    let (app, _home) = setup();
    let parent = submit(&app, research());
    let units = UnitStore::new(&app.db);
    let lease = TaskStore::new(&app.db)
        .start(&parent, "drill", 600, &now())
        .unwrap()
        .lease()
        .unwrap();
    let own = StepSpec {
        step_id: "gather".to_string(),
        title: "收集材料".to_string(),
        tool: "react".to_string(),
        arguments: json!({}),
        expected: String::new(),
    };
    units.ensure_steps(&parent, &lease, &[own], &now()).unwrap();
    units.start_step(&parent, &lease, "gather", &now()).unwrap();
    units
        .complete_step(&parent, &lease, "gather", ExecStatus::Failed, "外部结果未知", &now())
        .unwrap();
    units.set_step_failure_kind(&parent, &lease, "gather", "needs_human", &now()).unwrap();

    delegate_task(&app.db, &parent, "gather", "react", COST, 3, &now()).unwrap();
    let step = units.get_step(&parent, "gather").unwrap().unwrap();
    assert_eq!(step.status, ExecStatus::Failed);
    assert_eq!((step.output.as_str(), step.failure_kind.as_str()), ("外部结果未知", "needs_human"));
}

/// The same when the results are merged by hand, before the parent runs.
#[test]
fn a_replaced_failure_is_not_missing_from_a_result_merged_by_hand() {
    let (app, _home) = setup();
    let parent = submit(&app, research());
    let ds = DelegationStore::new(&app.db);
    let gaps = || task_gaps::of_task(&app.db, &parent).unwrap();
    let delegate = |title: &str, failure: &str| {
        delegate_task(&app.db, &parent, "one", "react", title, 3, &now()).unwrap();
        assert!(gaps().is_empty(), "{title} 还在进行");
        let child = ds.live_for_step(&parent, "one").unwrap().unwrap().child_task;
        ds.report_result(&child, &ChildResult::default(), failure, &now()).unwrap();
    };
    delegate(COST, "permanent");
    assert_eq!(gaps().len(), 1);
    delegate(RISK, "");
    consume_task(&app.db, &parent, &now()).unwrap();
    assert!(gaps().is_empty(), "{:?}", gaps());
}

/// A child that cannot be stored whole would never run, and its parent would
/// wait for it: the delegation fails as one, and can be made again.
#[test]
fn a_delegation_that_cannot_be_stored_whole_leaves_nothing() {
    for table in ["task_context", "task_run_params"] {
        let (app, _home) = setup();
        let parent = submit(&app, research());
        let ds = DelegationStore::new(&app.db);
        let delegate = || delegate_task(&app.db, &parent, "one", "react", COST, 3, &now());
        let tasks = || TaskStore::new(&app.db).list(None, 100).unwrap().len();
        app.db
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER broken BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT, 'disk'); END;"
            ))
            .unwrap();
        assert!(delegate().is_err(), "{table}");
        assert_eq!(tasks(), 1, "{table}");
        assert!(ds.list_for_parent(&parent).unwrap().is_empty(), "{table}");
        assert_eq!(step_status(&app.db, &parent, "one"), "missing", "{table}");

        app.db.conn().execute_batch("DROP TRIGGER broken").unwrap();
        delegate().unwrap();
        let child = ds.live_for_step(&parent, "one").unwrap().unwrap().child_task;
        assert!(RunParams::load(&app.db, &child).unwrap().is_some(), "{table}");
    }
}

/// However often a step is delegated, the parent has it once, under the
/// title of the subtask that answers for it.
#[test]
fn a_step_is_listed_once_as_what_its_subtask_does() {
    let (app, _home) = setup();
    let parent = submit(
        &app,
        json!({"goal": "研究两种方案", "subtasks": [{"title": COST, "kind": "react"}]}),
    );
    let ds = DelegationStore::new(&app.db);
    let delegate = |title: &str| {
        delegate_task(&app.db, &parent, "sub-1", "react", title, 3, &now()).unwrap();
        ds.live_for_step(&parent, "sub-1").unwrap().unwrap().child_task
    };
    let steps = || -> Vec<(String, String)> {
        let steps = UnitStore::new(&app.db).list_steps(&parent).unwrap();
        steps.into_iter().map(|s| (s.title, s.status.as_str().to_string())).collect()
    };
    let listed = |title: &str, status: &str| vec![(title.to_string(), status.to_string())];

    let first = ds.live_for_step(&parent, "sub-1").unwrap().unwrap().child_task;
    assert_eq!(delegate(RISK), first, "the subtask it has is still good");
    assert_eq!(steps(), listed(COST, "pending"));

    // Dropped and replaced at once, before the parent looked.
    cancel_task(&app.db, &first, "不需要了", &now()).unwrap();
    assert_ne!(delegate(RISK), first);
    assert_eq!(steps(), listed(RISK, "pending"));

    let (factory, _) = listening();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(
        sweep_until(&app, &mut worker, &parent, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(&app, &parent)
    );
    assert_eq!(steps(), listed(RISK, "done"));
    assert!(task_gaps::of_task(&app.db, &parent).unwrap().is_empty());
}

/// Delegating part of a task before it first ran takes none of its own steps.
#[test]
fn a_task_delegated_from_before_it_ran_still_does_its_own_steps() {
    let (app, _home) = setup();
    let parent = submit(&app, research());
    for step in ["one", "two"] {
        delegate_task(&app.db, &parent, step, "react", COST, 3, &now()).unwrap();
    }
    let (factory, asked) = listening();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(
        sweep_until(&app, &mut worker, &parent, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(&app, &parent)
    );
    let steps = UnitStore::new(&app.db).list_steps(&parent).unwrap();
    let ids: Vec<&str> = steps.iter().map(|s| s.step_id.as_str()).collect();
    assert_eq!(ids, ["gather", "artifact", "one", "two"]);
    assert_eq!(step_status(&app.db, &parent, "gather"), "done");
    let goal = research()["goal"].as_str().unwrap().to_string();
    let asked = asked.lock().unwrap();
    assert!(asked.iter().any(|text| text.contains(&goal) && !text.contains(COST)), "{asked:?}");
}

/// Delegated under the name of a step the task has itself, before it ran:
/// the task still does that step, once, and says so under its own title.
#[test]
fn a_step_delegated_under_the_name_of_an_own_one_is_done_once() {
    for name in ["gather", "artifact"] {
        let (app, _home) = setup();
        let parent = submit(&app, research());
        delegate_task(&app.db, &parent, "other", "react", RISK, 3, &now()).unwrap();
        delegate_task(&app.db, &parent, name, "react", COST, 3, &now()).unwrap();
        let (factory, _) = listening();
        let mut worker = ResidentWorker::with_routers(&app, Some(factory));
        assert!(
            sweep_until(&app, &mut worker, &parent, TaskStatus::Done, 30_000),
            "{name}：{}",
            sweep_detail(&app, &parent)
        );
        let steps = UnitStore::new(&app.db).list_steps(&parent).unwrap();
        let ids: Vec<&str> = steps.iter().map(|s| s.step_id.as_str()).collect();
        assert_eq!(ids, ["gather", "artifact", "other"], "{name}");
        assert!(steps.iter().all(|s| s.title != COST), "{name}");
        let events = EventLog::new(&app.db).events_since(&parent, 0, 1000).unwrap();
        let written = events.iter().filter(|e| e.kind == "artifact_written").count();
        assert_eq!(written, 1, "{name}");
        let out = app.home.join("task-out").join(&parent);
        assert!(out.join("research-v1.md").exists(), "{name}");
        assert!(!out.join("research-v2.md").exists(), "{name}");

        let child = DelegationStore::new(&app.db).live_for_step(&parent, name).unwrap();
        assert!(child.is_some(), "{name}：the subtask itself is kept");
    }
}

/// A parent that ran early hears from its subtasks one by one, more often
/// than a failing task may retry. Hearing from them is not failing.
#[test]
fn a_parent_of_many_subtasks_is_not_out_of_retries() {
    let (app, _home) = setup();
    let subtasks: Vec<_> =
        (1..=6).map(|n| json!({"title": format!("核对第 {n} 份材料"), "kind": "react"})).collect();
    let parent = submit(&app, json!({"goal": "核对材料", "subtasks": subtasks}));
    let store = TaskStore::new(&app.db);
    let ds = DelegationStore::new(&app.db);
    let run_early = |lease: &Lease| {
        let waits = run_join(&app.db, &parent, lease, &now()).unwrap().blocked.unwrap();
        store.block(&parent, Some(lease), BlockedKind::Children, &waits, &now()).unwrap();
    };
    run_early(&store.start(&parent, "cli", 600, &now()).unwrap().lease().unwrap());
    // The user looks in after each of the first ones.
    for n in 1..=4 {
        let child = ds.live_for_step(&parent, &format!("sub-{n}")).unwrap().unwrap().child_task;
        cancel_task(&app.db, &child, "不需要了", &now()).unwrap();
        report_child_if_delegated(&app.db, &child, &now()).unwrap();
        run_early(&store.start(&parent, "cli", 600, &now()).unwrap().lease().unwrap());
    }
    assert_eq!(store.get(&parent).unwrap().unwrap().retries, 0);

    let (factory, _) = listening();
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(
        sweep_until(&app, &mut worker, &parent, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(&app, &parent)
    );
}

/// The parent stopped to ask about a failed subtask, and the user delegated
/// its step again: the parent goes on once that one ended, well or not.
#[test]
fn replacing_a_subtask_that_needed_the_user_answers_the_parent() {
    for (failure, gaps) in [("", 0), ("permanent", 1)] {
        let (app, _home) = setup();
        let parent = submit(
            &app,
            json!({"goal": "研究两种方案", "subtasks": [{"title": COST, "kind": "react"}]}),
        );
        let ds = DelegationStore::new(&app.db);
        let child = || ds.live_for_step(&parent, "sub-1").unwrap().unwrap().child_task;
        // The subtasks end without a run here.
        let end = |failure: &str| {
            let id = child();
            let store = TaskStore::new(&app.db);
            let lease = store.start(&id, "drill", 600, &now()).unwrap().lease().unwrap();
            store.finish(&id, Some(&lease), &now()).unwrap();
            ds.report_result(&id, &ChildResult::default(), failure, &now()).unwrap();
        };
        let (factory, _) = listening();
        let mut worker = ResidentWorker::with_routers(&app, Some(factory));
        end("needs_human");
        assert!(worker.sweep_once());
        let stopped = TaskStore::new(&app.db).get(&parent).unwrap().unwrap();
        assert_eq!(stopped.blocked_kind, BlockedKind::Verification, "{failure}");
        assert!(!worker.sweep_once(), "nothing to do until the user answers");

        delegate_task(&app.db, &parent, "sub-1", "react", RISK, 3, &now()).unwrap();
        end(failure);
        assert!(
            sweep_until(&app, &mut worker, &parent, TaskStatus::Done, 30_000),
            "{failure}：{}",
            sweep_detail(&app, &parent)
        );
        assert_eq!(task_gaps::of_task(&app.db, &parent).unwrap().len(), gaps, "{failure}");
    }
}
