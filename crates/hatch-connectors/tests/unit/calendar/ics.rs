use super::*;
use hatch_core::time::to_rfc3339;

const ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n\
BEGIN:VEVENT\r\nUID:u1\r\nSUMMARY:部门周会\\, 第 45 周\r\nDTSTART;TZID=Asia/Shanghai:20261104T100000\r\nDTEND;TZID=Asia/Shanghai:20261104T110000\r\nLOCATION:3号会议\r\n 室\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:u2\r\nSUMMARY:Call\r\nDTSTART:20261104T060000Z\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:u3\r\nSUMMARY:年假\r\nDTSTART;VALUE=DATE:20261106\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nSUMMARY:floating\r\nDTSTART:20261105T090000\r\nDTEND:20261105T093000\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";

#[test]
fn parses_all_forms() {
    let tz: Tz = "Asia/Shanghai".parse().unwrap();
    let ev = parse_ics(ICS, &tz, "work.ics").unwrap();
    assert_eq!(ev.len(), 4);
    assert_eq!(ev[0].title, "部门周会, 第 45 周");
    assert_eq!(ev[0].location, "3号会议室");
    assert_eq!(to_rfc3339(&ev[0].starts_at), "2026-11-04T02:00:00Z");
    assert_eq!(to_rfc3339(&ev[1].ends_at), "2026-11-04T07:00:00Z");
    assert_eq!(to_rfc3339(&ev[2].starts_at), "2026-11-05T16:00:00Z");
    assert_eq!(to_rfc3339(&ev[2].ends_at), "2026-11-06T16:00:00Z");
    assert_eq!(to_rfc3339(&ev[3].starts_at), "2026-11-05T01:00:00Z");
    assert!(ev[3].uid.starts_with("evt_"));
    assert!(parse_ics("BEGIN:VEVENT\nSUMMARY:x\nEND:VEVENT", &tz, "s").is_err());
}
