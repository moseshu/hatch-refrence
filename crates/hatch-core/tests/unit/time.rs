use super::*;

#[test]
fn rfc3339_roundtrip() {
    let t = parse_rfc3339("2026-11-03T06:00:00Z").unwrap();
    assert_eq!(to_rfc3339(&t), "2026-11-03T06:00:00Z");
    let t2 = parse_rfc3339("2026-11-03T14:00:00+08:00").unwrap();
    assert_eq!(t, t2);
    assert!(parse_rfc3339("yesterday").is_err());
}

#[test]
fn local_formatting() {
    let tz = parse_tz("Asia/Shanghai").unwrap();
    let t = parse_rfc3339("2026-11-03T06:00:00Z").unwrap();
    assert_eq!(fmt_local(&t, &tz), "2026-11-03 14:00 (周二)");
    assert!(parse_tz("Mars/Base").is_err());
}
