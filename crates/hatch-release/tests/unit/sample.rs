use super::*;
use hatch_store::Db;

fn now() -> Timestamp {
    hatch_core::time::now()
}

#[test]
fn unscrubbed_trace_is_refused() {
    let db = Db::open_in_memory().unwrap();
    let store = SampleStore::new(&db);
    let err = store
        .record(
            "meeting-brief",
            FailureClass::Permission,
            Stage::Approve,
            "tsk_x",
            "s1",
            "审批被拒",
            false,
            &now(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("脱敏"));
    assert!(store.list_all(10).unwrap().is_empty());
}

#[test]
fn record_and_list_by_class() {
    let db = Db::open_in_memory().unwrap();
    let store = SampleStore::new(&db);
    store
        .record(
            "meeting-brief",
            FailureClass::Tool,
            Stage::Execute,
            "tsk_x",
            "s1",
            "工具超时（已脱敏）",
            true,
            &now(),
        )
        .unwrap();
    store
        .record(
            "meeting-brief",
            FailureClass::Tool,
            Stage::Execute,
            "tsk_y",
            "s1",
            "工具未知（已脱敏）",
            true,
            &now(),
        )
        .unwrap();
    assert_eq!(store.list_by_class(FailureClass::Tool).unwrap().len(), 2);
    assert_eq!(store.list_by_class(FailureClass::Model).unwrap().len(), 0);
    let counts = store.count_by_class().unwrap();
    assert_eq!(
        counts
            .iter()
            .find(|(c, _)| *c == FailureClass::Tool)
            .unwrap()
            .1,
        2
    );
    assert_eq!(counts.len(), 6);
}
