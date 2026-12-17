use super::*;
use hatch_core::time::parse_rfc3339;

fn ev(uid: &str) -> Event {
    Event {
        uid: uid.into(),
        title: "T".into(),
        starts_at: parse_rfc3339("2026-11-04T02:00:00Z").unwrap(),
        ends_at: parse_rfc3339("2026-11-04T03:00:00Z").unwrap(),
        location: String::new(),
        source: "test".into(),
        attendees: vec![],
    }
}

#[test]
fn conflict_record_round_trip() {
    let db = Db::open_in_memory().unwrap();
    let st = CaldavState::new(&db);
    let c = Conflict {
        uid: "u1".into(),
        calendar_url: "http://127.0.0.1:8090/cal/".into(),
        kind: "edit".into(),
        local_updated_at: "2026-11-03T00:00:00Z".into(),
        server_updated_at: "2026-11-03T01:00:00Z".into(),
        kept: "server".into(),
        local_snapshot: serde_json::to_string(&ev("u1")).unwrap(),
        status: "open".into(),
        created_at: "2026-11-03T02:00:00Z".into(),
        resolved_at: None,
    };
    st.record_conflict(&c).unwrap();
    let got = st.list_conflicts(true).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].local_event().unwrap().uid, "u1");
    assert!(st.get_conflict("missing").unwrap().is_none());
}
