//! Work left open belongs to the identity it was begun as, whichever
//! connector that is. The connectors here do not exist.

use super::approval_service_drill_helpers::{email_approval, link, make_task, setup};
use super::task_identity::{refuse_open_work, Identity};
use super::task_source::fixture;
use hatch_core::Result;
use hatch_plan::{latest_plan_approval, PlanStep, PlanStore, RiskLevel, StepStatus};
use hatch_policy::ApprovalQueue;
use hatch_tasks::{ExecStatus, StepSpec, TaskStore, UnitContext, UnitStore};
use serde_json::json;

#[test]
fn an_identity_admits_itself_and_nothing_else() {
    let staging = Identity::new("database", "staging");
    assert_eq!(Identity::parse(&staging.to_string()), Some(staging.clone()));
    // A subject may hold the separator.
    let repository = Identity::new("repository", "https://git.example/team/a");
    assert_eq!(Identity::parse(&repository.to_string()), Some(repository));
    assert_eq!(Identity::parse(""), None);

    let unnamed = Identity::new("database", " ");
    assert!(staging.admits(&staging));
    assert!(!staging.admits(&Identity::new("database", "production")));
    assert!(!staging.admits(&Identity::new("repository", "staging")));
    assert!(unnamed.admits(&staging), "a run may complete a record");
    assert!(!staging.admits(&unnamed), "but not pass for a known one unnamed");
}

/// Plan on one thing, crash, resume on another: the same for a repository,
/// a database and a tenant.
#[test]
fn open_work_stays_with_what_it_was_begun_on() {
    for (connector, one, other) in [
        ("repository", "team/a", "team/b"),
        ("database", "staging", "production"),
        ("cloud", "tenant-1", "tenant-2"),
    ] {
        let (db, _app, _home, now) = setup();
        let store = TaskStore::new(&db);
        let units = UnitStore::new(&db);
        let id = make_task(&db, "react", "fixture", &now);
        let lease = store.start(&id, "worker", 60, &now).unwrap().lease().unwrap();
        let begun = Identity::new(connector, one);
        let go_on = |run: &str| -> Result<()> {
            let task = store.get(&id).unwrap().unwrap();
            refuse_open_work(&db, &task, &begun, &Identity::new(connector, run), &now)
        };
        assert!(go_on(other).is_ok(), "nothing was begun yet");

        // Decided, and the process died before the calls ran.
        let step = StepSpec {
            step_id: "gather".into(),
            title: "改动".into(),
            tool: "agent.turn".into(),
            arguments: json!({}),
            expected: String::new(),
        };
        units.ensure_steps(&id, &lease, &[step], &now).unwrap();
        let turn = UnitContext { turn_id: "turn-1".into(), ..Default::default() };
        units.begin_unit(&id, &lease, "gather", &[], &turn, &now).unwrap();
        let refused = go_on(other).unwrap_err().to_string();
        assert!(refused.contains(one) && refused.contains(other), "{refused}");
        assert!(go_on(one).is_ok());

        // The step is done, but what it asked for is still undecided.
        units.complete_step(&id, &lease, "gather", ExecStatus::Done, "", &now).unwrap();
        assert!(go_on(other).is_ok());
        let approval = email_approval(&db, connector, &now);
        link(&db, &id, &approval, &now);
        assert!(go_on(other).is_err());
        assert!(go_on(one).is_ok());
        ApprovalQueue::new(&db).decide(&approval, false, "", &now).unwrap();
        assert!(go_on(other).is_ok());
    }
}

/// A plan was approved for what the task ran as. Its steps leave neither a
/// turn nor, between two of them, an open approval, and still nothing else
/// may take them over until the plan has ended.
#[test]
fn an_approved_plan_stays_with_what_it_was_approved_for() {
    let (db, _app, _home, now) = setup();
    let store = TaskStore::new(&db);
    let plans = PlanStore::new(&db);
    let id = make_task(&db, "plan", "fixture", &now);
    let step = |id: &str, status| PlanStep {
        id: id.into(),
        title: id.into(),
        tool: "fs_write".into(),
        arguments: json!({"path": id, "content": "x"}),
        files: vec![],
        expected: "已写入".into(),
        risk: RiskLevel::Low,
        status,
        output: String::new(),
        approval_id: None,
    };
    let (staging, production) =
        (Identity::new("database", "staging"), Identity::new("database", "production"));
    let go_on = |run: &Identity| -> Result<()> {
        refuse_open_work(&db, &store.get(&id).unwrap().unwrap(), &staging, run, &now)
    };
    let propose = |name: &str, first| {
        let steps = vec![step("one", first), step("two", StepStatus::Pending)];
        let plan = plans.create(name, "", "", steps, false, &now).unwrap();
        store.set_plan_id(&id, &plan.id, &now).unwrap();
        plan
    };

    let plan = propose("迁移", StepStatus::Pending);
    let asked = latest_plan_approval(&db, &plan).unwrap().unwrap();
    link(&db, &id, &asked.id, &now);
    assert!(go_on(&production).is_ok(), "nobody agreed to it yet");

    // The user said yes, and the process died before the plan took it in.
    ApprovalQueue::new(&db).decide(&asked.id, true, "", &now).unwrap();
    assert!(go_on(&production).is_err());
    plans.approve(&plan.id, "drill", "", &now).unwrap();
    let refused = go_on(&production).unwrap_err().to_string();
    assert!(refused.contains("staging") && refused.contains("production"), "{refused}");
    assert!(go_on(&staging).is_ok());

    // Asking again after a replan, with a step already done.
    let again = propose("重新规划", StepStatus::Done);
    let refused = go_on(&production).unwrap_err().to_string();
    assert!(refused.contains(&again.id), "{refused}");
    assert!(go_on(&staging).is_ok());
}

/// Once its plan has ended there is nothing left to carry on.
#[test]
fn an_ended_plan_holds_the_task_to_nothing() {
    let (db, _app, _home, now) = setup();
    let store = TaskStore::new(&db);
    let plans = PlanStore::new(&db);
    let id = make_task(&db, "plan", "fixture", &now);
    let plan = plans.create("迁移", "", "", vec![], false, &now).unwrap();
    store.set_plan_id(&id, &plan.id, &now).unwrap();
    let asked = latest_plan_approval(&db, &plan).unwrap().unwrap();
    ApprovalQueue::new(&db).decide(&asked.id, true, "", &now).unwrap();
    plans.approve(&plan.id, "drill", "", &now).unwrap();
    let go_on = || {
        let task = store.get(&id).unwrap().unwrap();
        let (one, other) = (Identity::new("cloud", "tenant-1"), Identity::new("cloud", "tenant-2"));
        refuse_open_work(&db, &task, &one, &other, &now)
    };
    assert!(go_on().is_err());
    plans.mark_completed(&plan.id, &now).unwrap();
    assert!(go_on().is_ok());
}

#[test]
fn a_fixture_world_is_known_by_its_directory() {
    let root = tempfile::tempdir().unwrap();
    let (one, other) = (root.path().join("one"), root.path().join("other"));
    std::fs::create_dir_all(&one).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    assert!(fixture(&one).admits(&fixture(&other.join("../one"))));
    assert!(!fixture(&one).admits(&fixture(&other)));
}
