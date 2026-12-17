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
fn hash_is_stable_and_change_sensitive() {
    let a = ev("u1");
    let mut b = ev("u1");
    assert_eq!(event_hash(&a), event_hash(&b));
    b.title = "changed".into();
    assert_ne!(event_hash(&a), event_hash(&b));
}

#[test]
fn server_updated_prefers_last_modified() {
    let ics = "BEGIN:VEVENT\nUID:u\nDTSTAMP:20261101T000000Z\nLAST-MODIFIED:20261102T030405Z\nEND:VEVENT";
    assert_eq!(server_updated(ics), "2026-11-02T03:04:05Z");
    assert_eq!(
        server_updated("BEGIN:VEVENT\nDTSTAMP:20261101T000000Z\nEND:VEVENT"),
        "2026-11-01T00:00:00Z"
    );
    assert_eq!(server_updated("BEGIN:VEVENT\nEND:VEVENT"), "");
}
