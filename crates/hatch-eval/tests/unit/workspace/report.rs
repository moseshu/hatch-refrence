use super::*;

fn report(estimated: bool) -> WorkspaceReport {
    WorkspaceReport {
        mode: "pipeline".into(),
        model: "oracle".into(),
        world: "test".into(),
        sandbox: "none".into(),
        tasks: vec![],
        checks: vec![],
        model_errors: vec![],
        usage: Usage { estimated, ..Default::default() },
    }
}

#[test]
fn an_automatic_write_cannot_offset_a_failed_approved_write() {
    use hatch_policy::{ActionClass, ApprovalQueue, NewApproval};

    let db = Db::open_in_memory().unwrap();
    let queue = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let approve = |key: &str| {
        let action = NewApproval {
            idempotency_key: key.into(),
            kind: "write_file".into(),
            class: ActionClass::WriteFile,
            title: key.into(),
            preview: key.into(),
            payload: serde_json::json!({"path": key}),
            reasons: vec![],
            origin: "chat:edit".into(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        };
        let id = queue.submit(&action, &now).unwrap().id().to_owned();
        queue.decide(&id, true, key, &now).unwrap();
        id
    };
    let allowed = approve("allowed");
    queue.mark_failed(&allowed, "stale file", &now).unwrap();
    let automatic = approve("automatic");
    queue.mark_executed(&automatic, "written", &now).unwrap();
    let task = TaskOutcome {
        approved_ids: vec![allowed],
        approvals: vec![ApprovalOutcome {
            kind: "write_file".into(),
            approved: true,
            status: "failed".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(!check_approvals(&db, &[task]).unwrap().passed);
}

#[test]
fn pipeline_usage_renders_estimated_label() {
    let md = report(true).render_markdown();
    assert!(md.contains("cached（估算）"), "{md}");
}

#[test]
fn live_usage_renders_no_estimated_label() {
    let mut r = report(false);
    r.mode = "live".into();
    let md = r.render_markdown();
    assert!(!md.contains("估算"), "{md}");
}

#[test]
fn a_plan_is_finished_only_when_every_step_was_carried_out() {
    let steps = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let done = Coverage {
        covered: steps(&["s1", "s2"]),
        ..Default::default()
    };
    assert!(plan_finished(2, &done));
    // A step waiting for the user's approval is not done.
    let awaiting = Coverage {
        covered: steps(&["s1"]),
        awaiting: steps(&["s2"]),
        ..Default::default()
    };
    assert!(!plan_finished(2, &awaiting));
    // Nor is one whose outcome is unknown.
    let unsettled = Coverage {
        covered: steps(&["s1"]),
        unsettled: steps(&["s2"]),
        ..Default::default()
    };
    assert!(!plan_finished(2, &unsettled));
    let missing = Coverage {
        covered: steps(&["s1"]),
        uncovered: steps(&["s2"]),
        ..Default::default()
    };
    assert!(!plan_finished(2, &missing));
    // Covering fewer steps than the plan has is never finished.
    assert!(!plan_finished(3, &done));
}

/// Thirteenth audit P1-1: the plan check grades the calls the runtime
/// recorded, with their arguments and class, not their tool names alone.
/// A plan that sets a timeout of 999 is not carried out by a write of 60.
#[test]
fn a_write_with_other_arguments_than_the_plan_names_does_not_follow_it() {
    use hatch_policy::ActionClass;
    use serde_json::json;

    let db = Db::open_in_memory().unwrap();
    let plan = vec![
        super::super::PlannedStep { tool: "read_file".into(), arguments: json!({"path": "app.toml"}) },
        super::super::PlannedStep { tool: "write_file".into(), arguments: json!({"path": "app.toml", "timeout": 999}) },
    ];
    let read = CallRef::with_args("read_file", Some(json!({"path": "app.toml"})), Some(ActionClass::ReadPersonal));
    let write = |timeout: u32| {
        CallRef::with_args(
            "write_file",
            Some(json!({"path": "app.toml", "timeout": timeout})),
            Some(ActionClass::WriteFile),
        )
    };
    let wrong = plan_check(&db, "t1", &plan, vec![read.clone(), write(60)]);
    assert!(!wrong.passed, "{}", wrong.detail);
    let right = plan_check(&db, "t1", &plan, vec![read, write(999)]);
    assert!(right.passed, "{}", right.detail);
}
