use super::*;
use std::sync::Arc;

#[test]
fn create_list_revoke_round_trip_with_audit() {
    let dir = tempfile::tempdir().unwrap();
    let app = Arc::new(App::open(Some(dir.path())).unwrap());
    // Create a read token and a write token.
    run_token(
        &app,
        DaemonTokenCmd::Create {
            name: "reader".to_string(),
            scope: vec!["read".to_string()],
        },
    )
    .unwrap();
    run_token(
        &app,
        DaemonTokenCmd::Create {
            name: "writer".to_string(),
            scope: vec!["write".to_string()],
        },
    )
    .unwrap();
    // The registry file holds only hashes, never plaintext.
    let path = registry_path(&app.home);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("reader") && text.contains("writer"));
    assert!(!text.contains("hatch_daemon_"), "注册表文件绝不能含 token 明文");
    // List works (prints only; no panic on populated registry).
    run_token(&app, DaemonTokenCmd::List).unwrap();
    // Revoke by name; a second revoke is an error.
    run_token(
        &app,
        DaemonTokenCmd::Revoke {
            name_or_id: "reader".to_string(),
        },
    )
    .unwrap();
    assert!(run_token(
        &app,
        DaemonTokenCmd::Revoke {
            name_or_id: "reader".to_string(),
        },
    )
    .is_err());
    // Audit trail has both events, with name/id but no plaintext.
    let tail = app.db.audit_tail(10).unwrap();
    let has = |event: &str, name: &str| {
        tail.iter()
            .any(|e| e.event == event && e.detail.contains(name))
    };
    assert!(has("daemon_token_created", "reader"), "{tail:?}");
    assert!(has("daemon_token_created", "writer"), "{tail:?}");
    assert!(has("daemon_token_revoked", "reader"), "{tail:?}");
    assert!(
        !tail.iter().any(|e| e.detail.contains("hatch_daemon_")),
        "审计里绝不能出现 token 明文"
    );
}

#[test]
fn duplicate_and_bad_names_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let app = Arc::new(App::open(Some(dir.path())).unwrap());
    run_token(
        &app,
        DaemonTokenCmd::Create {
            name: "a".to_string(),
            scope: vec![],
        },
    )
    .unwrap();
    assert!(run_token(
        &app,
        DaemonTokenCmd::Create {
            name: "a".to_string(),
            scope: vec![],
        },
    )
    .is_err());
    assert!(run_token(
        &app,
        DaemonTokenCmd::Create {
            name: "bad name!".to_string(),
            scope: vec![],
        },
    )
    .is_err());
    assert!(run_token(
        &app,
        DaemonTokenCmd::Create {
            name: "b".to_string(),
            scope: vec!["admin".to_string()],
        },
    )
    .is_err());
}
