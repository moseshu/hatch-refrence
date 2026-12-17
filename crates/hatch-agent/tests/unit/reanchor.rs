use super::*;
use hatch_plan::{RiskLevel, StepStatus};
use serde_json::json;

fn step(id: &str, tool: &str, args: Value) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: format!("做 {id}"),
        tool: tool.into(),
        arguments: args,
        files: vec![],
        expected: format!("{id} 做完"),
        risk: RiskLevel::Low,
        status: StepStatus::Pending,
        output: String::new(),
        approval_id: None,
    }
}

fn plan() -> Plan {
    // Built through the store so the literal stays small; status is
    // Draft here (render/coverage never check it) — the turn-level
    // bind tests in tests/reanchor.rs cover Approved.
    let db = hatch_store::Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let store = hatch_plan::PlanStore::new(&db);
    let plan = store
        .create(
            "整理资料",
            "资料齐整",
            "",
            vec![
                step("s1", "memory_search", json!({"query": "x"})),
                step("s2", "fs_read", json!({"path": "a.txt"})),
            ],
            true,
            &now,
        )
        .unwrap();
    store.set_current_step(&plan.id, Some("s1"), &now).unwrap();
    store.upsert_milestone(&plan.id, "初稿", false, &now).unwrap();
    store.get(&plan.id).unwrap().unwrap()
}

fn read(name: &str, args: Value) -> CallRef {
    CallRef::with_args(name, Some(args), Some(ActionClass::ReadPersonal))
}

fn write(name: &str, args: Value) -> CallRef {
    CallRef::with_args(name, Some(args), Some(ActionClass::WriteFile))
}

#[test]
fn anchor_step_interval() {
    assert!(is_anchor_step(0, 2));
    assert!(!is_anchor_step(1, 2));
    assert!(is_anchor_step(2, 2));
    assert!(is_anchor_step(4, 2));
    assert!(is_anchor_step(3, 1), "N=1 anchors every step");
    assert!(is_anchor_step(5, 0), "N=0 normalises to 1");
}

#[test]
fn render_anchor_names_goal_steps_and_milestones() {
    let text = render_anchor(&plan(), &["s1".to_string()]);
    assert!(text.contains("资料齐整"), "{text}");
    assert!(text.contains("整理资料"), "{text}");
    assert!(text.contains("做 s1") && text.contains("s1 做完"), "{text}");
    assert!(text.contains("做 s2") && text.contains("s2 做完"), "{text}");
    assert!(text.contains("初稿"), "{text}");
    assert!(text.contains("← current step"), "{text}");
    assert!(text.contains("[x] 做 s1"), "{text}");
    assert!(text.contains("[ ] 做 s2"), "{text}");
}

#[test]
fn coverage_matches_name_and_args() {
    let steps = plan().steps;
    let calls = vec![
        read("memory_search", json!({"query": "x"})),
        CallRef::named("delegate"),
        off("memory_search"),
        off("web_search"),
    ];
    let cov = check_coverage(&steps, &calls);
    assert_eq!(cov.covered, vec!["s1"]);
    assert_eq!(cov.uncovered, vec!["s2"]);
    assert_eq!(cov.off_plan, vec!["memory_search", "web_search"]);
}

#[test]
fn coverage_empty_step_args_and_unknown_call_args() {
    let steps = vec![step("s1", "memory_search", json!({}))];
    // Step declares no arguments: any arguments match.
    let cov = check_coverage(&steps, &[read("memory_search", json!({"query": "anything"}))]);
    assert_eq!(cov.covered, vec!["s1"]);
    // Call arguments unknown (eval name-only): name alone decides.
    let cov = check_coverage(&steps, &[CallRef::named("memory_search")]);
    assert_eq!(cov.covered, vec!["s1"]);
    let cov = check_coverage(&steps, &[CallRef::named("web_search")]);
    assert!(cov.covered.is_empty() && cov.off_plan == vec!["web_search"]);
}

fn off(name: &str) -> CallRef {
    // An off-plan read with dummy arguments (name matches no step's args).
    read(name, json!({"query": "off-plan"}))
}

#[test]
fn drift_needs_n_consecutive_off_plan_reads() {
    let steps = plan().steps;
    assert!(check_drift(&steps, &[off("memory_search")], 2).is_none(), "one off-plan read is tolerated");
    let two = vec![off("memory_search"), off("web_search")];
    let d = check_drift(&steps, &two, 2).unwrap();
    assert!(d.reason.contains("2 consecutive"), "{}", d.reason);
    // An on-plan call resets the streak.
    let reset = vec![
        off("memory_search"),
        read("memory_search", json!({"query": "x"})),
        off("web_search"),
    ];
    assert!(check_drift(&steps, &reset, 2).is_none());
    // Neutral calls neither reset nor extend the streak.
    let neutral = vec![off("memory_search"), CallRef::named("delegate"), off("web_search")];
    assert!(check_drift(&steps, &neutral, 2).is_some());
}

#[test]
fn drift_on_first_off_plan_write() {
    let steps = plan().steps;
    let d = check_drift(&steps, &[write("fs_write", json!({"path": "x"}))], 2).unwrap();
    assert!(d.reason.contains("mutating call"), "{}", d.reason);
    // Unknown class counts as a read: no immediate trigger.
    let unknown = vec![CallRef::named("fs_write")];
    assert!(check_drift(&steps, &unknown, 2).is_none());
    let unknown2 = vec![CallRef::named("fs_write"), CallRef::named("fs_write")];
    assert!(check_drift(&steps, &unknown2, 2).is_some(), "two unknowns still drift");
}

#[test]
fn state_changing_classes() {
    for c in [
        ActionClass::ReadPersonal,
        ActionClass::DraftMessage,
        ActionClass::FetchWeb,
        ActionClass::BrowseLocal,
    ] {
        assert!(!is_state_changing(c), "{c:?}");
    }
    for c in [
        ActionClass::WriteMemory,
        ActionClass::SendMessage,
        ActionClass::WriteCalendar,
        ActionClass::DeleteData,
        ActionClass::Payment,
        ActionClass::WriteFile,
        ActionClass::ExecCommand,
        ActionClass::BrowserSubmit,
    ] {
        assert!(is_state_changing(c), "{c:?}");
    }
}
