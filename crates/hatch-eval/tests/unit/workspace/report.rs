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
