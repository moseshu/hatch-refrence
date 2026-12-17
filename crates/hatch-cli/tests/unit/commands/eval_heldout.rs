use super::*;

#[test]
fn only_the_current_manifest_justifies_the_private_error_message() {
    let out = tempfile::tempdir().unwrap();
    let manifest = out.path().join("run.json");
    let failure = |issue| anyhow::anyhow!("private input marker").context(issue);
    for (issue, message) in [
        (SetupError::Configuration, "模型配置读取失败"),
        (SetupError::Output, "输出目录不可用"),
    ] {
        let result = public_error(out.path(), "current", failure(issue)).to_string();
        assert!(result.contains(message));
        assert!(!result.contains("private input marker"));
    }
    std::fs::write(&manifest, r#"{"run_id":"old"}"#).unwrap();
    let error = public_error(out.path(), "current", failure(SetupError::Output)).to_string();
    assert!(error.contains("输出目录不可用"));
    std::fs::write(&manifest, r#"{"run_id":"current"}"#).unwrap();
    let error = public_error(out.path(), "current", failure(SetupError::Output)).to_string();
    assert!(error.contains("本次私有运行清单"));
    assert!(!error.contains("private input marker"));
}

#[test]
fn a_frozen_checkout_rejects_tracked_and_untracked_changes() {
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
    };
    git(&["init", "-q"]);
    let tracked = repo.path().join("tracked.txt");
    std::fs::write(&tracked, "before").unwrap();
    git(&["add", "tracked.txt"]);
    git(&[
        "-c",
        "user.name=Eval",
        "-c",
        "user.email=eval@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "fixture",
    ]);
    let frozen = clean_checkout(repo.path()).unwrap();
    std::fs::write(&tracked, "after").unwrap();
    assert!(clean_checkout(repo.path()).is_err());
    git(&["restore", "tracked.txt"]);
    assert_eq!(clean_checkout(repo.path()).unwrap(), frozen);
    std::fs::write(repo.path().join("untracked.txt"), "new").unwrap();
    assert!(clean_checkout(repo.path()).is_err());
}

#[cfg(unix)]
#[test]
fn preflight_accepts_independent_operations_and_continuity_packs() {
    let repo_worlds = hatch_eval::world::default_world_dir()
        .parent()
        .unwrap()
        .to_owned();
    let out_parent = tempfile::tempdir().unwrap();
    let out = out_parent.path().join("private-out");

    // Synthetic independent operations pack.
    let ops_pack = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ops_pack.path().join("project")).unwrap();
    std::fs::write(
        ops_pack.path().join("project/note.md"),
        "Status confirmed: north dock.",
    )
    .unwrap();
    std::fs::write(ops_pack.path().join("mails.json"), "[]").unwrap();
    let ops_world = serde_json::json!({
        "name": "cli-ops-heldout",
        "persona": {
            "name": "Ops Tester",
            "email": "ops@cli-heldout.invalid",
            "timezone": "Asia/Shanghai"
        },
        "now": "2032-04-10T09:00:00+08:00",
        "tasks": [{
            "id": "dock-check",
            "prompt": "独立留出办公与证据测试：读取 note.md 并输出 JSON 结论。",
            "sources": {
                "ZX-9001": {
                    "kind": "file",
                    "path": "note.md",
                    "contains": "north dock"
                }
            },
            "checks": [{
                "name": "dock-check/dock",
                "kind": "claim",
                "key": "dock",
                "status": "confirmed",
                "value": "north dock",
                "sources": ["ZX-9001"],
                "read": []
            }]
        }]
    });
    let ops_caps = serde_json::json!({
        "world": "cli-ops-heldout",
        "domain": "independent-cli-operations-domain",
        "difficulty": ["cross-source"],
        "inputs": ["text", "workspace"],
        "artifacts": ["structured-answer"],
        "tasks": {
            "dock-check": [{
                "check": "dock-check/dock",
                "abilities": [2, 4]
            }]
        }
    });
    std::fs::write(
        ops_pack.path().join("operations.json"),
        serde_json::to_vec(&ops_world).unwrap(),
    )
    .unwrap();
    std::fs::write(
        ops_pack.path().join("capabilities.json"),
        serde_json::to_vec(&ops_caps).unwrap(),
    )
    .unwrap();
    assert_eq!(
        preflight(ops_pack.path(), &repo_worlds, &out, None).unwrap(),
        Driver::Operations
    );

    // Synthetic independent continuity pack (proactive scenario).
    let cont_pack = tempfile::tempdir().unwrap();
    let cont_world = serde_json::json!({
        "name": "cli-cont-heldout",
        "persona": {
            "name": "Continuity Tester",
            "email": "cont@cli-heldout.invalid",
            "timezone": "Asia/Shanghai"
        },
        "tasks": [{
            "kind": "proactive",
            "now": "2032-05-10T08:00:00+08:00",
            "id": "quiet-check",
            "prompt": "独立留出主动提醒测试：这周有哪些需要留意的事项？",
            "mails": [{
                "uid": 1,
                "message_id": "<1@cli-heldout.invalid>",
                "from_name": "",
                "from": "archive@cli-heldout.invalid",
                "subject": "归档通知",
                "date": "2032-05-09T10:00:00+08:00",
                "body": "历史记录已归档，无需处理。"
            }],
            "events": [],
            "memories": [],
            "distractors": ["归档通知"],
            "expected": []
        }]
    });
    let cont_caps = serde_json::json!({
        "world": "cli-cont-heldout",
        "domain": "independent-cli-continuity-domain",
        "difficulty": ["broad-prompt", "distractors"],
        "inputs": ["text", "mail"],
        "artifacts": ["cited-reminders"],
        "tasks": {
            "quiet-check": [
                { "check": "quiet-check/source coverage", "abilities": [11] },
                { "check": "quiet-check/no distractor reminders", "abilities": [11] },
                { "check": "quiet-check/response format", "abilities": [] }
            ]
        }
    });
    std::fs::write(
        cont_pack.path().join("continuity.json"),
        serde_json::to_vec(&cont_world).unwrap(),
    )
    .unwrap();
    std::fs::write(
        cont_pack.path().join("capabilities.json"),
        serde_json::to_vec(&cont_caps).unwrap(),
    )
    .unwrap();
    assert_eq!(
        preflight(cont_pack.path(), &repo_worlds, &out, None).unwrap(),
        Driver::Continuity
    );

    // Mixed pack (both continuity.json and operations.json) must be rejected.
    std::fs::write(cont_pack.path().join("operations.json"), "{}").unwrap();
    let err = preflight(cont_pack.path(), &repo_worlds, &out, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("只包含一种"), "{err}");

    // Synthetic independent probe pack (1x1 transparent PNG base64).
    let probe_pack = tempfile::tempdir().unwrap();
    let tiny_png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    std::fs::write(probe_pack.path().join("sample.png.b64"), tiny_png_b64).unwrap();
    let probe_world = serde_json::json!({
        "name": "cli-probe-heldout",
        "tasks": [{
            "id": "read-sample",
            "prompt": "独立留出视觉测试：读取示例图中的站号字段。",
            "kind": "vision",
            "image": "sample.png.b64",
            "fields": {
                "station_code": "ZX-9910"
            }
        }]
    });
    let probe_caps = serde_json::json!({
        "world": "cli-probe-heldout",
        "domain": "independent-cli-probe-domain",
        "difficulty": ["image-only"],
        "inputs": ["text", "image"],
        "artifacts": ["structured-answer"],
        "tasks": {
            "read-sample": [{
                "check": "image field station_code",
                "abilities": [4]
            }]
        }
    });
    std::fs::write(
        probe_pack.path().join("probe.json"),
        serde_json::to_vec(&probe_world).unwrap(),
    )
    .unwrap();
    std::fs::write(
        probe_pack.path().join("capabilities.json"),
        serde_json::to_vec(&probe_caps).unwrap(),
    )
    .unwrap();
    assert_eq!(
        preflight(probe_pack.path(), &repo_worlds, &out, None).unwrap(),
        Driver::Probe
    );
}
