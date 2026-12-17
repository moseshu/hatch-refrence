use super::*;

#[test]
fn snapshot_and_rewind_round_trip() {
    let db = Db::open_in_memory().unwrap();
    let d = tempfile::tempdir().unwrap();
    let ws = Workspace::new(d.path()).unwrap();
    let now = hatch_core::time::now();
    let store = CheckpointStore::new(&db);
    ws.write_atomic("a.txt", b"v1").unwrap();
    let cp1 = store.snapshot(&ws, "a.txt", "chat:s", "ap1", &now).unwrap();
    ws.write_atomic("a.txt", b"v2").unwrap();
    let cp_new = store.snapshot(&ws, "new.txt", "chat:s", "ap2", &now).unwrap();
    ws.write_atomic("new.txt", b"fresh").unwrap();

    assert!(store.rewind(&cp1, &now).unwrap().contains("已恢复"));
    assert_eq!(std::fs::read(d.path().join("a.txt")).unwrap(), b"v1");
    store.rewind(&cp_new, &now).unwrap();
    assert!(!d.path().join("new.txt").exists());
    // Rewinds are checkpointed too: 2 originals + 2 undo snapshots.
    assert_eq!(store.list(10).unwrap().len(), 4);
    let undo = store.list(10).unwrap().into_iter().find(|c| c.origin == "rewind" && c.path == "a.txt").unwrap();
    store.rewind(&undo.id, &now).unwrap();
    assert_eq!(std::fs::read(d.path().join("a.txt")).unwrap(), b"v2");
    assert!(store.rewind("cp_missing", &now).is_err());
}
