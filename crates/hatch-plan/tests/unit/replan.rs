use super::*;
use crate::plan::{PlanStatus, PlanStep, RiskLevel};
use hatch_store::Db;
use serde_json::json;

fn now() -> Timestamp {
    hatch_core::time::now()
}

fn step(id: &str, tool: &str) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: format!("步骤 {id}"),
        tool: tool.into(),
        arguments: json!({}),
        files: vec![],
        expected: format!("完成 {id}"),
        risk: RiskLevel::Low,
        status: StepStatus::Pending,
        output: String::new(),
        approval_id: None,
    }
}

fn make_plan(db: &Db) -> String {
    let store = PlanStore::new(db);
    let plan = store
        .create(
            "做点事",
            "做点事",
            "",
            vec![
                step("s1", "fs_read"),
                step("s2", "fs_read"),
                step("s3", "fs_read"),
            ],
            false,
            &now(),
        )
        .unwrap();
    store.set_goal(&plan.id, "做点事", &now()).unwrap();
    plan.id
}

#[test]
fn replan_resets_only_affected_steps() {
    let db = Db::open_in_memory().unwrap();
    let id = make_plan(&db);
    let store = PlanStore::new(&db);
    // s1 and s2 are done (with outputs); s3 is still pending.
    store
        .record_step(&id, 0, StepStatus::Done, "s1 的结果", None, &now())
        .unwrap();
    store
        .record_step(&id, 1, StepStatus::Done, "s2 的结果", None, &now())
        .unwrap();
    let diff = replan_local(
        &db,
        &id,
        1,
        &[ReplanStep {
            step_id: "s2".into(),
            edit: None,
        }],
        "s2 读的资源版本变了",
        &now(),
    )
    .unwrap();
    assert_eq!(diff.from_version, 1);
    assert_eq!(diff.to_version, 2);
    assert_eq!(diff.changed_ids(), vec!["s2"]);
    assert_eq!(diff.unchanged_ids(), vec!["s1", "s3"]);
    assert_eq!(diff.reset_count(), 1);
    let plan = store.get(&id).unwrap().unwrap();
    assert_eq!(plan.version, 2);
    assert_eq!(plan.goal, "做点事", "重规划不得改目标");
    assert_eq!(plan.steps[0].status, StepStatus::Done);
    assert_eq!(
        plan.steps[0].output, "s1 的结果",
        "未受影响的已完成步骤原样不动"
    );
    assert_eq!(plan.steps[1].status, StepStatus::Pending);
    assert_eq!(plan.steps[1].output, "", "重做的步骤输出已清");
    assert_eq!(plan.steps[2].status, StepStatus::Pending);
    assert_eq!(plan.status, PlanStatus::PendingApproval, "新版本需重新批准");
    assert!(plan.approved_steps_json.is_empty(), "旧批准快照已清");
}

#[test]
fn replan_with_new_definition_edits_the_step() {
    let db = Db::open_in_memory().unwrap();
    let id = make_plan(&db);
    let diff = replan_local(
        &db,
        &id,
        1,
        &[ReplanStep {
            step_id: "s1".into(),
            edit: Some(StepEdit {
                tool: Some("fs_list".into()),
                ..Default::default()
            }),
        }],
        "换个工具重读",
        &now(),
    )
    .unwrap();
    assert_eq!(diff.changes[0].change, ChangeKind::Edited);
    let plan = PlanStore::new(&db).get(&id).unwrap().unwrap();
    assert_eq!(plan.steps[0].tool, "fs_list");
    assert_eq!(plan.steps[0].status, StepStatus::Pending);
}

#[test]
fn replan_refuses_stale_version_and_unknown_steps() {
    let db = Db::open_in_memory().unwrap();
    let id = make_plan(&db);
    assert!(replan_local(&db, &id, 9, &[], "x", &now()).is_err());
    assert!(replan_local(
        &db,
        &id,
        1,
        &[ReplanStep {
            step_id: "sX".into(),
            edit: None
        }],
        "x",
        &now(),
    )
    .is_err());
}
