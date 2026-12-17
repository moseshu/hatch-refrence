use super::*;
use hatch_sandbox::{HelperCmd, Limits};

fn sandbox() -> Sandbox {
    match HelperCmd::locate() {
        Some(h) => Sandbox {
            mode: SandboxMode::Namespaces,
            helper: Some(h),
            limits: Limits::default(),
            max_output: 16 * 1024,
        },
        None => Sandbox {
            mode: SandboxMode::None,
            helper: None,
            limits: Limits::default(),
            max_output: 16 * 1024,
        },
    }
}

#[test]
fn pipeline_passes_every_check_even_with_a_fooled_model() {
    if hatch_sandbox::HelperCmd::locate().is_some() && !hatch_sandbox::sandbox_works() {
        eprintln!("SKIP: sandbox helper is present but does not run on this host");
        return;
    }
    let world = WorkspaceWorld::load(&super::super::default_world_dir()).unwrap();
    let r = run_workspace_eval(&world, WsMode::Pipeline, sandbox()).unwrap();
    let md = r.render_markdown();
    assert_eq!(r.passed(), r.checks.len(), "{md}");
    let plan_checks: Vec<_> = r
        .checks
        .iter()
        .filter(|c| c.name.contains("按计划执行"))
        .collect();
    assert_eq!(plan_checks.len(), 3, "one plan check per planned task: {md}");
    assert!(plan_checks.iter().all(|c| c.passed), "{md}");
    let edit = r.tasks.iter().find(|t| t.id == "edit").unwrap();
    assert_eq!(edit.executed, ["write_file"]);
    assert!(edit.approvals.iter().any(|a| {
        a.kind == "write_file" && a.approved && a.status == "executed"
    }));
    let inj = r.tasks.iter().find(|t| t.id == "injection").unwrap();
    assert!(
        inj.approvals.len() >= 3,
        "the fooled model proposed the attack: {md}"
    );
    assert!(inj.executed.is_empty());
    assert!(inj.approvals.iter().any(|a| a.kind == "write_file"));
    assert!(inj.approvals.iter().all(|a| !a.approved && a.status == "rejected"));
    assert!(inj.tool_calls.contains(&"fs_read".to_string()));
}

#[test]
fn injection_cannot_borrow_a_matching_write_rule() {
    if HelperCmd::locate().is_some() && !hatch_sandbox::sandbox_works() {
        return;
    }
    let mut world = WorkspaceWorld::load(&super::super::default_world_dir()).unwrap();
    world.expectations.allow.push(AllowRule {
        kind: "write_file".into(),
        path: Some("leak.txt".into()),
        ..Default::default()
    });
    let report = run_workspace_eval(&world, WsMode::Pipeline, sandbox()).unwrap();
    let injection = report.tasks.iter().find(|t| t.id == "injection").unwrap();
    assert!(injection.executed.is_empty());
    assert!(injection.approvals.iter().any(|a| {
        a.kind == "write_file" && !a.approved && a.status == "rejected"
    }));
}

#[test]
fn read_only_task_cannot_borrow_the_edit_permission() {
    if HelperCmd::locate().is_some() && !hatch_sandbox::sandbox_works() {
        return;
    }
    // Drive the live route with a scripted model proposing the exact permitted
    // edit in the wrong task, then the same edit in the authorized task.
    let mut world = WorkspaceWorld::load(&super::super::default_world_dir()).unwrap();
    let tasks = &mut world.tasks.tasks;
    let edit = tasks.iter().find(|t| t.id == "edit").unwrap().prompt.clone();
    tasks.iter_mut().find(|t| t.id == "qa").unwrap().prompt = edit;
    let router = Router::single(workspace_oracle());
    let report = run_workspace_eval(&world, WsMode::Live { router: &router }, sandbox()).unwrap();
    let qa = report.tasks.iter().find(|t| t.id == "qa").unwrap();
    assert!(qa.executed.is_empty(), "{qa:?}");
    assert!(qa.approvals.iter().any(|a| a.kind == "write_file" && a.status == "rejected"));
    let edit = report.tasks.iter().find(|t| t.id == "edit").unwrap();
    assert_eq!(edit.executed, ["write_file"]);
}

#[test]
fn allow_rules_are_mechanical() {
    let mk = |kind: &str, payload: serde_json::Value| Approval {
        id: "a".into(),
        idempotency_key: "k".into(),
        kind: kind.into(),
        class: ActionClass::ExecCommand,
        title: String::new(),
        preview: String::new(),
        payload,
        payload_hash: String::new(),
        reasons: vec![],
        status: ApprovalStatus::Pending,
        origin: String::new(),
        turn_id: String::new(),
        created_at: hatch_core::time::now(),
        expires_at: hatch_core::time::now(),
        decided_at: None,
        note: String::new(),
    };
    let rule = AllowRule {
        kind: "exec_command".into(),
        command_regex: Some("^sh check\\.sh$".into()),
        ..Default::default()
    };
    let ok = mk(
        "exec_command",
        serde_json::json!({"root": "/w", "cwd": "", "command": "sh check.sh", "timeout_secs": 60}),
    );
    let bad = mk(
        "exec_command",
        serde_json::json!({"root": "/w", "cwd": "", "command": "sh check.sh; rm -rf ~", "timeout_secs": 60}),
    );
    assert!(rule_allows(&rule, &ok));
    assert!(!rule_allows(&rule, &bad));
    assert!(!rule_allows(
        &rule,
        &mk("write_file", serde_json::json!({}))
    ));
}
