use super::*;

#[test]
fn times() {
    let tz = chrono_tz::Asia::Shanghai;
    let a = parse_user_time("2026-11-04 15:00", &tz).unwrap();
    let b = parse_user_time("2026-11-04T07:00:00Z", &tz).unwrap();
    assert_eq!(a, b);
    assert!(parse_user_time("明天", &tz).is_err());
    let names = default_registry().names();
    assert_eq!(names.len(), 13);
    for expected in [
        "schedule_create",
        "schedule_list",
        "schedule_delete",
        "ask_user",
        "approval_status",
    ] {
        assert!(names.iter().any(|n| n == expected), "{names:?}");
    }
}
