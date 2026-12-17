use super::*;
use hatch_store::Db;

fn now() -> Timestamp {
    hatch_core::time::now()
}

fn skills() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("brief".to_string(), "1".to_string()),
        ("triage".to_string(), "2".to_string()),
    ])
}

#[test]
fn prompt_hash_is_order_stable() {
    let a = prompt_sha256(&[("b", "two"), ("a", "one")]);
    let b = prompt_sha256(&[("a", "one"), ("b", "two")]);
    assert_eq!(a, b);
    let c = prompt_sha256(&[("a", "one"), ("b", "three")]);
    assert_ne!(a, c);
    assert_eq!(a.len(), 64);
}

#[test]
fn exactly_one_active_and_rollback_target() {
    let db = Db::open_in_memory().unwrap();
    let store = ReleaseStore::new(&db);
    let r1 = store
        .create("hash1", &skills(), "1", "first", &now())
        .unwrap();
    let r2 = store
        .create("hash2", &skills(), "1", "second", &now())
        .unwrap();
    assert!(store.active().unwrap().is_none());
    store.activate(&r1.id).unwrap();
    assert_eq!(store.active().unwrap().unwrap().id, r1.id);
    store.activate(&r2.id).unwrap();
    assert_eq!(store.active().unwrap().unwrap().id, r2.id);
    // Rollback target is the previous release.
    assert_eq!(store.previous().unwrap().unwrap().id, r1.id);
    store.activate(&r1.id).unwrap();
    assert_eq!(store.active().unwrap().unwrap().id, r1.id);
    // Activating an unknown release fails.
    assert!(store.activate("rel_missing").is_err());
}
