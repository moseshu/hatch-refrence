use super::*;
use hatch_store::Db;

#[test]
fn checkpoint_compat_rules() {
    assert_eq!(
        check_checkpoint_compat(Some(19), 19),
        CheckpointCompat::Compatible
    );
    assert_eq!(
        check_checkpoint_compat(Some(17), 19),
        CheckpointCompat::OlderRestorable {
            from_schema: Some(17)
        }
    );
    assert_eq!(
        check_checkpoint_compat(None, 19),
        CheckpointCompat::OlderRestorable { from_schema: None }
    );
    assert!(matches!(
        check_checkpoint_compat(Some(99), 19),
        CheckpointCompat::NewerBlocked { .. }
    ));
    assert_eq!(policy_note(Some("1"), "1"), None);
    assert_eq!(policy_note(None, "1"), None);
    assert!(policy_note(Some("0"), "1").is_some());
}

#[test]
fn verify_release_reports_each_gate() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let rel = crate::manifest::ReleaseStore::new(&db)
        .create("hash", &Default::default(), "1", "v1", &now)
        .unwrap();
    // No active release yet: check 2 fails, the rest pass.
    let checks = verify_release(
        &db,
        &rel.id,
        &[("snp_old".into(), Some(17), Some("0".into()))],
        19,
        "1",
    )
    .unwrap();
    assert_eq!(checks.len(), 5);
    assert!(checks[0].passed);
    assert!(!checks[1].passed);
    assert!(checks[2].passed);
    assert!(checks[2].detail.contains("可恢复"));
    assert!(checks[3].passed);
    assert!(checks[4].passed);
    // A future checkpoint blocks the release.
    let checks = verify_release(
        &db,
        &rel.id,
        &[("snp_future".into(), Some(99), None)],
        19,
        "1",
    )
    .unwrap();
    assert!(!checks[2].passed);
    assert!(checks[2].detail.contains("不可恢复"));
    // Unknown release fails check 1.
    let checks = verify_release(&db, "rel_missing", &[], 19, "1").unwrap();
    assert!(!checks[0].passed);
}
