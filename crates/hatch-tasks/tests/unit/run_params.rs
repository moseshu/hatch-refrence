use super::*;
use hatch_core::time::now;
use hatch_store::Db;

#[test]
fn save_get_and_replace_roundtrip() {
    let db = Db::open_in_memory().unwrap();
    let store = TaskRunParams::new(&db);
    let t = now();
    assert!(store.get("tsk_missing").unwrap().is_none());
    store
        .save("tsk_1", "hash-a", r#"{"kind":"meeting-brief"}"#, &t)
        .unwrap();
    let row = store.get("tsk_1").unwrap().unwrap();
    assert_eq!(row.payload_hash, "hash-a");
    assert_eq!(row.params_json, r#"{"kind":"meeting-brief"}"#);
    // Replace (the idempotency repair path) overwrites in place.
    store
        .save("tsk_1", "hash-b", r#"{"kind":"weekly-report"}"#, &t)
        .unwrap();
    let row = store.get("tsk_1").unwrap().unwrap();
    assert_eq!(row.payload_hash, "hash-b");
    assert_eq!(row.params_json, r#"{"kind":"weekly-report"}"#);
}
