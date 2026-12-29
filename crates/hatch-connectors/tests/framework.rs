//! Local notes connector, timeout handling, and manifest loading.

use hatch_connectors::framework::manifest::{ConnectorManifest, OpDef};
use hatch_connectors::framework::registry::load_dir;
use hatch_connectors::framework::runner;
use serde_json::json;
use std::collections::HashMap;
use std::time::Duration;

fn notes_manifest() -> ConnectorManifest {
    ConnectorManifest {
        name: "notes".into(),
        command: env!("CARGO_BIN_EXE_hatch-notes-connector").into(),
        args: vec![],
        env: vec!["HATCH_NOTES_DIR".into()],
        token_ref: None,
        token_env: "CONNECTOR_TOKEN".into(),
        timeout_secs: 10,
        ops: vec![
            OpDef { name: "status".into(), description: "status".into(), read_only: true, args_schema: json!({}) },
            OpDef { name: "list_notes".into(), description: "list".into(), read_only: true, args_schema: json!({}) },
            OpDef { name: "read_note".into(), description: "read".into(), read_only: true, args_schema: json!({}) },
            OpDef { name: "write_note".into(), description: "write".into(), read_only: false, args_schema: json!({}) },
            OpDef { name: "delete_note".into(), description: "delete".into(), read_only: false, args_schema: json!({}) },
        ],
        connect_guidance: "Set HATCH_NOTES_DIR to a notes directory.".into(),
    }
}

fn env_notes(dir: &std::path::Path) -> HashMap<String, String> {
    HashMap::from([(
        "HATCH_NOTES_DIR".to_string(),
        dir.to_string_lossy().into_owned(),
    )])
}

#[test]
fn notes_connector_end_to_end_via_runner() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let m = notes_manifest();
    let env = env_notes(&notes);

    let s = runner::status(&m, &env);
    assert!(s.ok, "status should pass: {}", s.detail);

    let r = runner::call(&m, "write_note", &json!({"name": "hello", "content": "world"}), &env)
        .unwrap();
    assert_eq!(r["written"], true);

    let r = runner::call(&m, "list_notes", &json!({}), &env).unwrap();
    assert_eq!(r["notes"], json!(["hello"]));

    let r = runner::call(&m, "read_note", &json!({"name": "hello"}), &env).unwrap();
    assert_eq!(r["content"], "world");

    let e = runner::call(&m, "read_note", &json!({"name": "missing"}), &env).unwrap_err();
    assert!(e.to_string().contains("not_found"), "{e}");

    let r = runner::call(&m, "delete_note", &json!({"name": "hello"}), &env).unwrap();
    assert_eq!(r["deleted"], true);
    let r = runner::call(&m, "list_notes", &json!({}), &env).unwrap();
    assert_eq!(r["notes"], json!([]));
}

#[test]
fn notes_connector_rejects_bad_names_and_unknown_ops() {
    let dir = tempfile::tempdir().unwrap();
    let m = notes_manifest();
    let env = env_notes(dir.path());
    let e = runner::call(&m, "write_note", &json!({"name": "../evil", "content": "x"}), &env)
        .unwrap_err();
    assert!(e.to_string().contains("invalid_args"), "{e}");
    let e = runner::call(&m, "explode", &json!({}), &env).unwrap_err();
    assert!(e.to_string().contains("unknown_op"), "{e}");
}

#[test]
fn status_reports_guidance_when_unconfigured() {
    let m = notes_manifest();
    let s = runner::status(&m, &HashMap::new());
    assert!(!s.ok);
    assert!(s.detail.contains("not_configured"), "{}", s.detail);
    assert!(s.guidance.contains("HATCH_NOTES_DIR"), "{}", s.guidance);
}

#[test]
fn timeout_kills_a_hung_connector() {
    let m = ConnectorManifest {
        name: "hung".into(),
        command: "sleep".into(),
        args: vec!["30".into()],
        timeout_secs: 1,
        ops: vec![OpDef { name: "status".into(), ..Default::default() }],
        ..Default::default()
    };
    let start = std::time::Instant::now();
    let e = runner::call(&m, "status", &json!({}), &HashMap::new()).unwrap_err();
    assert!(e.to_string().contains("timed out"), "{e}");
    assert_eq!(e.kind(), "unknown_outcome", "it had the request when it was stopped");
    assert!(start.elapsed() < Duration::from_secs(10), "must fail fast, not hang");
}

#[test]
fn registry_loads_manifests_from_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("notes.toml"),
        "name = \"notes\"\ncommand = \"hatch-notes-connector\"\n[[ops]]\nname = \"status\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("broken.toml"), "name = \n").unwrap();
    let (manifests, warnings) = load_dir(dir.path());
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].name, "notes");
    assert_eq!(warnings.len(), 1);
}
