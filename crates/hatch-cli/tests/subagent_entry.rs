//! The shipped child must always load its configuration, even when it
//! inherits a script variable from a test runner.

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn production_child_ignores_scripted_model_environment() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    std::fs::write(&script, r#"[{"exit":42}]"#).unwrap();
    let task = serde_json::json!({
        "run_id": "sa_isolation", "agent_type": "explore", "task": "lookup",
        "instructions": "", "max_steps": 1, "depth": 1, "max_depth": 2,
        "max_parallel": 1, "max_tasks": 1, "session": "session",
        "parent_ref": "session:session", "tainted": false, "origin": "test",
        "user_name": "test", "user_email": "", "tz": "UTC", "workload": "main",
        "tools": [], "memory_context": [], "skills": [], "home": null,
        "workspace": null, "scratch_dir": dir.path().join("scratch"),
        "timeout_secs": 5, "grants": []
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_hatch"))
        .arg("__subagent-run")
        .env_remove(hatch_agent::subagent::SOCKET_ENV)
        .env("HATCH_TEST_SUBAGENT_SCRIPT", script)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep stdin open so the orphan watchdog cannot end the test early.
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{task}").unwrap();
    let result = child.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(2), "{error}");
    assert!(error.contains("缺少 home"), "{error}");
}
