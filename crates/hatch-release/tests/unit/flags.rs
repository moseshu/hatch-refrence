use super::*;
use hatch_store::Db;

fn now() -> Timestamp {
    hatch_core::time::now()
}

#[test]
fn unset_flag_defaults_to_on() {
    let db = Db::open_in_memory().unwrap();
    let store = FlagStore::new(&db);
    assert_eq!(store.get("new_task_entry").unwrap(), None);
    assert!(store.is_enabled("new_task_entry").unwrap());
    assert!(ensure_new_task_entry(&db).is_ok());
}

#[test]
fn off_blocks_entry_and_on_reopens_it() {
    let db = Db::open_in_memory().unwrap();
    let store = FlagStore::new(&db);
    store.set(NEW_TASK_ENTRY, false, &now()).unwrap();
    assert!(!store.is_enabled(NEW_TASK_ENTRY).unwrap());
    let err = ensure_new_task_entry(&db).unwrap_err();
    assert!(err.to_string().contains("新任务入口已关闭"));
    store.set(NEW_TASK_ENTRY, true, &now()).unwrap();
    assert!(ensure_new_task_entry(&db).is_ok());
    assert_eq!(
        store.list().unwrap(),
        vec![(NEW_TASK_ENTRY.to_string(), true)]
    );
}
