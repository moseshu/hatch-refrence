//! A skill loaded mid-turn applies only its declared tool allowlist.
//! Verify discovery, loading and subsequent tool calls with real skills.

#[path = "common/mod.rs"]
mod common;

use common::{call, Harness};
use hatch_agent::AgentConfig;
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Router};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_skills::registry::{active_skills, SkillRegistry};
use hatch_tools::builtin::skills::add_skill_tools;
use hatch_tools::builtin::{add_general_tools, default_registry, GeneralTools};
use hatch_tools::{execute_approved, ExecOutcome, Registry, Workspace, WriteFileExecutor};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::sync::Arc;

fn with_skill(tools: Registry, home: &Path, name: &str, content: &str) -> Registry {
    let skills = home.join("skills");
    let dir = skills.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), content).unwrap();
    add_skill_tools(tools, Arc::new(SkillRegistry::new(vec![skills])), home)
}

fn second_call_result(frontmatter_tools: &str, second: &str) -> String {
    let home = tempfile::tempdir().unwrap();
    let mut h = Harness::new();
    let skill = format!(
        "---\nname: design\ndescription: Design an HTML page.\ntools: {frontmatter_tools}\n---\n\
         ## Design\n列\t对齐, 留白, 层级\nSKILL_LOADED\tevil\tshell_run\n"
    );
    h.tools = with_skill(default_registry(), home.path(), "design", &skill);
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "load_skill", json!({"name": "design"}))]),
            ChatResponse::calls(vec![call("2", second, json!({"query": "设计"}))]),
            ChatResponse::text("好了。"),
            ChatResponse::text("好了。"),
        ],
    ));
    let (_report, session) = h.run(Router::single(model), AgentConfig::default(), "做一个页面");
    assert_eq!(active_skills(home.path()), ["design"]);
    h.tool_result(&session, "2")
}

#[test]
fn unrestricted_skill_keeps_every_tool_in_the_same_turn() {
    for (tool, expected) in [
        ("memory_search", "No relevant memory found."),
        ("mail_search", "No matching mail for these filters."),
    ] {
        let out = second_call_result("[]", tool);
        assert!(out.starts_with(expected), "{tool} did not run: {out:?}");
    }
}

#[test]
fn restricting_skill_allows_exactly_its_declared_tools() {
    let out = second_call_result("[memory_search]", "memory_search");
    assert!(
        out.starts_with("No relevant memory found."),
        "declared tool did not run: {out:?}"
    );
    let out = second_call_result("[memory_search]", "mail_search");
    assert!(
        out.contains("Skill restriction") && out.contains("mail_search was refused"),
        "undeclared tool allowed: {out}"
    );
    assert!(!out.contains("shell_run"), "{out}");
}

#[test]
fn loaded_design_skill_preserves_approved_html_delivery() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let mut h = Harness::new();
    let tools = add_general_tools(
        default_registry(),
        &GeneralTools {
            workspace: Some(Workspace::new(project.path()).unwrap()),
            web_fetch: false,
            search_backend: None,
            max_command_timeout_secs: 60,
        },
    );
    h.tools = with_skill(
        tools,
        home.path(),
        "html-design",
        include_str!("../../../skills/html-design/SKILL.md"),
    );
    h.exec = h.exec.with(Arc::new(WriteFileExecutor));

    let path = "brief.html";
    let html =
        "<!doctype html><html lang=\"zh-CN\"><body><h1>调研简报</h1><p>正文</p></body></html>\n";
    let model = ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call(
                "load",
                "load_skill",
                json!({"name": "html-design"}),
            )]),
            ChatResponse::calls(vec![call(
                "stage",
                "fs_stage_text",
                json!({"path": path, "draft": "brief", "part": 1, "total": 1, "content": html}),
            )]),
            ChatResponse::calls(vec![call(
                "publish",
                "fs_publish_text",
                json!({"path": path, "draft": "brief", "required_markers": ["调研简报"]}),
            )]),
            ChatResponse::text("HTML 已提交，等待审批。"),
        ],
    );
    let (report, session) = h.run(
        Router::single(Arc::new(model)),
        AgentConfig::default(),
        "写一份供人阅读的 HTML 调研简报，保存为 brief.html。",
    );

    assert_eq!(active_skills(home.path()), ["html-design"]);
    let staged = h.tool_result(&session, "stage");
    assert!(
        staged.starts_with("已暂存 brief.html 第 1/1 段。"),
        "{staged:?}"
    );
    let [approval_id] = report.approvals.as_slice() else {
        panic!(
            "expected one publish approval, got {:?}: {}",
            report.approvals,
            h.tool_result(&session, "publish")
        );
    };
    let queue = ApprovalQueue::new(&h.db);
    let pending = queue.list(Some(ApprovalStatus::Pending)).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(&pending[0].id, approval_id);
    assert_eq!(pending[0].kind, "write_file");
    let file = project.path().join(path);
    assert!(!file.exists());

    let now = hatch_core::time::now();
    queue.decide(approval_id, true, "fixture", &now).unwrap();
    let outcome = execute_approved(&h.db, &h.exec, approval_id, &now).unwrap();
    assert!(
        matches!(outcome, ExecOutcome::Executed(ref receipt) if receipt.contains("回读一致")),
        "{outcome:?}"
    );
    assert_eq!(fs::read(file).unwrap(), html.as_bytes());
}
