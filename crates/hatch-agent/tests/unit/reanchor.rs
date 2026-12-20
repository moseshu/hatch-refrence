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

#[test]
fn only_calls_that_ran_finish_steps() {
    let s1 = json!({"query": "x"});
    let s2 = json!({"query": "y"});
    let steps = vec![
        step("s1", "memory_search", s1.clone()),
        step("s2", "memory_search", s2.clone()),
    ];
    // Matching a step without running it leaves the step open, and is
    // still on the plan's trajectory (no drift, not off-plan).
    let tried = vec![read("memory_search", s1.clone()).at(CallStage::Attempted)];
    let cov = check_coverage(&steps, &tried);
    assert!(cov.covered.is_empty() && cov.off_plan.is_empty(), "{cov:?}");
    assert_eq!(cov.uncovered, vec!["s1", "s2"]);
    assert!(check_drift(&steps, &tried, 1).is_none());
    // Queued for approval: neither done nor open.
    let queued = vec![
        read("memory_search", s1.clone()),
        write("memory_search", s2.clone()).at(CallStage::Awaiting),
    ];
    let cov = check_coverage(&steps, &queued);
    assert_eq!(
        (cov.covered, cov.awaiting),
        (vec!["s1".to_string()], vec!["s2".to_string()])
    );
    assert!(cov.uncovered.is_empty());
    // Once it runs, the step is done and no longer waiting.
    let ran = vec![
        write("memory_search", s2.clone()).at(CallStage::Awaiting),
        write("memory_search", s2),
    ];
    let cov = check_coverage(&steps, &ran);
    assert_eq!(cov.covered, vec!["s2"]);
    assert!(cov.awaiting.is_empty(), "{cov:?}");
}

#[test]
fn identical_steps_are_finished_one_call_each() {
    let args = json!({"query": "x"});
    let steps = vec![
        step("s1", "memory_search", args.clone()),
        step("s2", "memory_search", args.clone()),
    ];
    let once = vec![read("memory_search", args.clone())];
    assert_eq!(check_coverage(&steps, &once).uncovered, vec!["s2"]);
    let twice = vec![
        read("memory_search", args.clone()),
        read("memory_search", args.clone()),
    ];
    let cov = check_coverage(&steps, &twice);
    assert_eq!(cov.covered, vec!["s1", "s2"]);
    // A third identical call is a repeat on the plan, not off-plan.
    let thrice = vec![read("memory_search", args.clone()); 3];
    assert!(check_coverage(&steps, &thrice).off_plan.is_empty());
}

#[test]
fn a_tool_search_is_neither_work_nor_drift() {
    let steps = plan().steps;
    let search = CallRef::with_args("find_tool", Some(json!({"query": "grid"})), None)
        .at(CallStage::Discovery);
    let calls = vec![search.clone(), search.clone(), search];
    assert!(check_drift(&steps, &calls, 2).is_none());
    let cov = check_coverage(&steps, &calls);
    assert!(cov.covered.is_empty() && cov.off_plan.is_empty(), "{cov:?}");
    // The same name without the discovery fact is judged like any call.
    let named = vec![CallRef::named("find_tool"), CallRef::named("find_tool")];
    assert!(check_drift(&steps, &named, 2).is_some());
}

#[test]
fn only_writes_a_step_names_may_take_effect() {
    let steps = vec![step("s1", "grid_apply", json!({"mode": "look"}))];
    // The step's own call, as a write or a read, may run.
    assert!(plan_permits(&steps, &write("grid_apply", json!({"mode": "look"}))));
    // A write with other arguments may not, although the tool matches.
    assert!(!plan_permits(&steps, &write("grid_apply", json!({"mode": "change"}))));
    // A read off the plan is left to the drift check.
    assert!(plan_permits(&steps, &read("archive_read", json!({"path": "a.md"}))));
    // Unknown class counts as a read.
    assert!(plan_permits(
        &steps,
        &CallRef::with_args("archive_read", Some(json!({})), None)
    ));
}

fn queued(name: &str, args: Value, approval: &str) -> CallRef {
    write(name, args)
        .at(CallStage::Awaiting)
        .via(Some(approval.into()))
}

#[test]
fn one_approval_carries_out_at_most_one_step() {
    let args = json!({"cell": "A1"});
    let steps = vec![
        step("s1", "board_set", args.clone()),
        step("s2", "board_set", args.clone()),
    ];
    // The same pending approval proposed twice waits on one step.
    let twice = vec![
        queued("board_set", args.clone(), "apr_1"),
        queued("board_set", args.clone(), "apr_1"),
    ];
    let cov = check_coverage(&steps, &twice);
    assert_eq!((cov.awaiting, cov.uncovered), (vec!["s1".to_string()], vec!["s2".to_string()]));
    // Found executed twice: one step done.
    let done = |a: &str| write("board_set", args.clone()).via(Some(a.into()));
    let cov = check_coverage(&steps, &[done("apr_1"), done("apr_1")]);
    assert_eq!((cov.covered, cov.uncovered), (vec!["s1".to_string()], vec!["s2".to_string()]));
    // Waiting, then run: the approval finishes the step it held.
    let cov = check_coverage(&steps, &[queued("board_set", args.clone(), "apr_1"), done("apr_1")]);
    assert_eq!(cov.covered, vec!["s1"]);
    assert!(cov.awaiting.is_empty(), "{cov:?}");
    assert_eq!(cov.uncovered, vec!["s2"]);
    // Two approvals: two steps.
    let cov = check_coverage(&steps, &[done("apr_1"), done("apr_2")]);
    assert_eq!(cov.covered, vec!["s1", "s2"]);
}

#[test]
fn an_unknown_outcome_holds_its_step_for_reconciliation() {
    let steps = plan().steps;
    let ran = vec![read("memory_search", json!({"query": "x"})).at(CallStage::Unsettled)];
    let cov = check_coverage(&steps, &ran);
    assert_eq!(cov.unsettled, vec!["s1"]);
    assert_eq!(cov.uncovered, vec!["s2"]);
    assert!(cov.covered.is_empty());
}

#[test]
fn the_anchor_shows_each_step_state() {
    let p = plan();
    let cov = Coverage {
        awaiting: vec!["s1".into()],
        unsettled: vec!["s2".into()],
        ..Default::default()
    };
    let text = render_anchor_with(&p, &cov);
    assert!(text.contains("[~] 做 s1"), "{text}");
    assert!(text.contains("[?] 做 s2"), "{text}");
}

#[test]
fn a_step_without_arguments_is_no_wildcard_for_a_write() {
    let steps = vec![
        step("s1", "ledger_record", json!({})),
        step("s2", "ledger_record", json!({"entry": "a"})),
        step("s3", "ledger_record", json!({"entry": "a"})),
    ];
    // Only a call with no arguments is the empty step's call.
    assert!(!plan_permits(&steps[..1], &write("ledger_record", json!({"entry": "b"}))));
    assert!(plan_permits(&steps[..1], &write("ledger_record", json!({}))));
    assert_eq!(
        authorizing_steps(&steps, &write("ledger_record", json!({}))),
        vec!["s1"]
    );
    // Identical steps are all candidates, in plan order.
    assert_eq!(
        authorizing_steps(&steps, &write("ledger_record", json!({"entry": "a"}))),
        vec!["s2", "s3"]
    );
    // A call whose arguments are unknown authorizes nothing.
    assert!(authorizing_steps(&steps, &CallRef::with_args("ledger_record", None, Some(ActionClass::WriteFile))).is_empty());
}
