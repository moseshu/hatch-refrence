use super::*;

fn ev(uid: &str, s: &str, e: &str) -> Event {
    Event {
        uid: uid.into(),
        title: uid.into(),
        starts_at: parse_rfc3339(s).unwrap(),
        ends_at: parse_rfc3339(e).unwrap(),
        location: String::new(),
        source: "test".into(),
        attendees: vec![],
    }
}

#[test]
fn conflicts_and_free_slots() {
    let db = Db::open_in_memory().unwrap();
    let c = CalendarRepo::new(&db);
    let tz: Tz = "Asia/Shanghai".parse().unwrap();
    // 10:00-11:00 and 14:00-16:00 Shanghai on 2026-11-04.
    c.upsert(&ev("a", "2026-11-04T02:00:00Z", "2026-11-04T03:00:00Z"))
        .unwrap();
    c.upsert(&ev("b", "2026-11-04T06:00:00Z", "2026-11-04T08:00:00Z"))
        .unwrap();
    let s = parse_rfc3339("2026-11-04T06:30:00Z").unwrap();
    assert_eq!(
        c.conflicts(&s, &(s + Duration::hours(1))).unwrap()[0].uid,
        "b"
    );
    let s = parse_rfc3339("2026-11-04T03:00:00Z").unwrap();
    assert!(
        c.conflicts(&s, &(s + Duration::hours(1)))
            .unwrap()
            .is_empty(),
        "back-to-back is not a conflict"
    );
    let from = parse_rfc3339("2026-11-04T00:00:00Z").unwrap();
    let until = parse_rfc3339("2026-11-04T12:00:00Z").unwrap();
    let slots = c
        .free_slots(&from, &until, Duration::hours(1), (9, 18), &tz, 10)
        .unwrap();
    let starts: Vec<String> = slots
        .iter()
        .map(|(s, _)| hatch_core::time::fmt_local(s, &tz))
        .collect();
    assert_eq!(starts[0], "2026-11-04 09:00 (周三)");
    assert_eq!(starts[1], "2026-11-04 11:00 (周三)");
    assert!(starts
        .iter()
        .all(|s| !s.contains("14:") && !s.contains("15:")));
    assert!(c
        .upsert(&ev("bad", "2026-11-04T02:00:00Z", "2026-11-04T01:00:00Z"))
        .is_err());
    assert!(c.delete("a").unwrap());
}

#[test]
fn attendees_round_trip() {
    let db = Db::open_in_memory().unwrap();
    let c = CalendarRepo::new(&db);
    let mut e = ev("g", "2026-11-04T02:00:00Z", "2026-11-04T03:00:00Z");
    e.attendees = vec![
        "li.lei@corp.example".into(),
        "han.mei@partner.example".into(),
    ];
    c.upsert(&e).unwrap();
    let got = c.get("g").unwrap().unwrap();
    assert_eq!(got.attendees, e.attendees);
    // Upsert with a changed roster overwrites, not merges.
    e.attendees = vec!["li.lei@corp.example".into()];
    c.upsert(&e).unwrap();
    assert_eq!(c.get("g").unwrap().unwrap().attendees, e.attendees);
    // Events without guests stay empty (pre-v25 rows default '[]').
    c.upsert(&ev("h", "2026-11-04T04:00:00Z", "2026-11-04T05:00:00Z"))
        .unwrap();
    assert!(c.get("h").unwrap().unwrap().attendees.is_empty());
}
