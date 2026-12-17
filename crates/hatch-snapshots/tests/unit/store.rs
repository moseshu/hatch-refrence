use super::*;
use hatch_core::time::now;

fn store(dir: &Path) -> SnapshotStore {
    SnapshotStore::new(&dir.join("snapshots"))
}

#[test]
fn create_and_restore_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    fs::write(&a, "v1").unwrap();
    fs::write(&b, "v2").unwrap();
    let s = store(dir.path());
    let m = s.create(&[a.clone(), b.clone()], "test", &now()).unwrap();
    assert_eq!(m.files.len(), 2);
    assert!(m.files.iter().all(|f| f.exists));
    assert_eq!(m.files[0].size, 2);
    fs::write(&a, "v1-modified").unwrap();
    fs::remove_file(&b).unwrap();
    let report = s.restore(&m.id, &now()).unwrap();
    assert_eq!(report.restored, vec![a.display().to_string(), b.display().to_string()]);
    assert!(report.removed.is_empty());
    assert_eq!(fs::read_to_string(&a).unwrap(), "v1");
    assert_eq!(fs::read_to_string(&b).unwrap(), "v2");
    // The pre-restore snapshot holds the modified state.
    let pre = s.get(&report.pre_restore_id).unwrap();
    assert_eq!(pre.files[0].size, "v1-modified".len() as u64);
    assert!(!pre.files[1].exists);
}

#[test]
fn absent_file_is_removed_on_restore() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.txt");
    let s = store(dir.path());
    let m = s.create(std::slice::from_ref(&missing), "test", &now()).unwrap();
    assert!(!m.files[0].exists);
    fs::write(&missing, "created later").unwrap();
    let report = s.restore(&m.id, &now()).unwrap();
    assert_eq!(report.removed, vec![missing.display().to_string()]);
    assert!(!missing.exists());
}

#[test]
fn unknown_id_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    assert!(matches!(s.get("snp_nope"), Err(Error::NotFound(_))));
    assert!(matches!(s.restore("snp_nope", &now()), Err(Error::NotFound(_))));
    assert!(matches!(s.get("../escape"), Err(Error::Invalid(_))));
    assert!(matches!(s.get(""), Err(Error::Invalid(_))));
}

#[test]
fn list_is_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    let f = dir.path().join("f.txt");
    fs::write(&f, "x").unwrap();
    // Explicit timestamps: two snapshots in the same second share a
    // created_at string, and the id tiebreak is random — so pin the
    // order with the clock instead of the wall clock.
    let earlier = hatch_core::time::parse_rfc3339("2026-01-01T00:00:00Z").unwrap();
    let later = hatch_core::time::parse_rfc3339("2026-01-02T00:00:00Z").unwrap();
    let first = s.create(std::slice::from_ref(&f), "one", &earlier).unwrap();
    let second = s.create(std::slice::from_ref(&f), "two", &later).unwrap();
    let listed = s.list().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, second.id);
    assert_eq!(listed[1].id, first.id);
}

#[test]
fn directory_and_symlink_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    assert!(matches!(
        s.create(&[dir.path().to_path_buf()], "test", &now()),
        Err(Error::Invalid(_))
    ));
    let target = dir.path().join("real.txt");
    fs::write(&target, "real").unwrap();
    let link = dir.path().join("link.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(matches!(
        s.create(&[link], "test", &now()),
        Err(Error::Invalid(_))
    ));
}
