use super::*;
use crate::plan::{PlanStep, RiskLevel, StepStatus};
use hatch_tools::builtin::default_registry;
use serde_json::json;

fn reg() -> Registry {
    default_registry()
}

fn ws() -> (tempfile::TempDir, Workspace) {
    let d = tempfile::tempdir().unwrap();
    let w = Workspace::new(d.path()).unwrap();
    (d, w)
}

fn step(id: &str, tool: &str, args: Value) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: "t".into(),
        tool: tool.into(),
        arguments: args,
        files: vec![],
        expected: "ok".into(),
        risk: RiskLevel::Low,
        status: StepStatus::Pending,
        output: String::new(),
        approval_id: None,
    }
}

#[test]
fn parses_plain_and_fenced_json() {
    let reg = reg();
    let (_d, w) = ws();
    let text = "好的，计划如下：\n```json\n{\"steps\": [{\"id\": \"s1\", \"title\": \"查记忆\", \"tool\": \"memory_search\", \"arguments\": {\"query\": \"x\"}, \"files\": [], \"expected\": \"找到\", \"risk\": \"low\"}]}\n```";
    let steps = parse_plan_json(text, &reg, Some(&w)).unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].tool, "memory_search");
}

#[test]
fn rejects_malformed_json() {
    let reg = reg();
    assert!(parse_plan_json("no json at all", &reg, None).is_err());
    assert!(parse_plan_json("{\"steps\": []}", &reg, None).is_err());
    assert!(parse_plan_json("{\"steps\": \"nope\"}", &reg, None).is_err());
    assert!(parse_plan_json("{\"nope\": []}", &reg, None).is_err());
}

#[test]
fn rejects_unknown_tool_and_duplicate_ids() {
    let reg = reg();
    let bad_tool = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"rm_rf\", \"arguments\": {}, \"expected\": \"x\"}]}";
    assert!(parse_plan_json(bad_tool, &reg, None)
        .unwrap_err()
        .to_string()
        .contains("unknown tool"));
    let dup = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"memory_search\", \"arguments\": {\"query\": \"x\"}, \"expected\": \"x\"}, {\"id\": \"s1\", \"title\": \"t\", \"tool\": \"memory_search\", \"arguments\": {\"query\": \"x\"}, \"expected\": \"x\"}]}";
    assert!(parse_plan_json(dup, &reg, None)
        .unwrap_err()
        .to_string()
        .contains("重复"));
}

#[test]
fn rejects_missing_required_arguments() {
    let reg = reg();
    // propose_event requires `title` + `start`; a step that invents
    // `summary` instead must fail at plan time, not at execution.
    let bad = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"propose_event\", \"arguments\": {\"summary\": \"会议\", \"start\": \"2026-11-22 10:00\"}, \"expected\": \"x\"}]}";
    let err = parse_plan_json(bad, &reg, None).unwrap_err().to_string();
    assert!(err.contains("缺少必填参数"), "{err}");
    assert!(err.contains("title"), "{err}");
    // With the required arguments present the same step passes.
    let ok = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"propose_event\", \"arguments\": {\"title\": \"会议\", \"start\": \"2026-11-22 10:00\"}, \"expected\": \"x\"}]}";
    assert!(parse_plan_json(ok, &reg, None).is_ok());
    // A null does not count as provided.
    let null_arg = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"memory_search\", \"arguments\": {\"query\": null}, \"expected\": \"x\"}]}";
    assert!(parse_plan_json(null_arg, &reg, None).is_err());
}

#[test]
fn rejects_path_escape_and_missing_workspace() {
    let (_d, w) = ws();
    let reg = hatch_tools::builtin::add_general_tools(
        default_registry(),
        &hatch_tools::builtin::GeneralTools {
            workspace: Some(w.clone()),
            web_fetch: false,
            search_backend: None,
            max_command_timeout_secs: 60,
        },
    );
    let esc = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"fs_read\", \"arguments\": {\"path\": \"../secret\"}, \"files\": [\"../secret\"], \"expected\": \"x\"}]}";
    assert!(parse_plan_json(esc, &reg, Some(&w)).is_err());
    // A `path` argument alone is checked too, even if `files` is empty.
    let esc2 = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"fs_read\", \"arguments\": {\"path\": \"/etc/passwd\"}, \"expected\": \"x\"}]}";
    assert!(parse_plan_json(esc2, &reg, Some(&w)).is_err());
    // No workspace at all: any file touch is rejected.
    let f = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"fs_read\", \"arguments\": {\"path\": \"a.txt\"}, \"expected\": \"x\"}]}";
    assert!(parse_plan_json(f, &reg, None).is_err());
    // …but a file-free step is fine without a workspace.
    let ok = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"memory_search\", \"arguments\": {\"query\": \"x\"}, \"expected\": \"x\"}]}";
    assert!(parse_plan_json(ok, &reg, None).is_ok());
    // A path inside the workspace passes.
    std::fs::write(w.root().join("a.txt"), "hi").unwrap();
    let inside = "{\"steps\": [{\"id\": \"s1\", \"title\": \"t\", \"tool\": \"fs_read\", \"arguments\": {\"path\": \"a.txt\"}, \"files\": [\"a.txt\"], \"expected\": \"x\"}]}";
    assert!(parse_plan_json(inside, &reg, Some(&w)).is_ok());
}

#[test]
fn deviation_detection_covers_all_cases() {
    let a = vec![
        step("s1", "memory_search", json!({"query": "x"})),
        step("s2", "memory_search", json!({"query": "y"})),
    ];
    assert!(detect_deviation(&a, &a).is_none());
    // Changed tool.
    let mut changed = a.clone();
    changed[0].tool = "web_search".into();
    assert!(matches!(
        detect_deviation(&a, &changed),
        Some(Deviation::ChangedStep { .. })
    ));
    // Changed arguments.
    let mut changed = a.clone();
    changed[1].arguments = json!({"query": "z"});
    assert!(matches!(
        detect_deviation(&a, &changed),
        Some(Deviation::ChangedStep { .. })
    ));
    // Changed files.
    let mut changed = a.clone();
    changed[0].files = vec!["evil.txt".into()];
    assert!(matches!(
        detect_deviation(&a, &changed),
        Some(Deviation::ChangedStep { .. })
    ));
    // Extra step.
    let mut extra = a.clone();
    extra.push(step("s3", "memory_search", json!({"query": "q"})));
    assert!(matches!(
        detect_deviation(&a, &extra),
        Some(Deviation::ExtraStep { .. })
    ));
    // Skipped step.
    let missing = vec![a[0].clone()];
    assert!(matches!(
        detect_deviation(&a, &missing),
        Some(Deviation::MissingStep { .. })
    ));
    // Reordered steps: position 0 now holds s2.
    let reordered = vec![a[1].clone(), a[0].clone()];
    assert!(
        detect_deviation(&a, &reordered).is_some(),
        "reordering is a deviation"
    );
}
