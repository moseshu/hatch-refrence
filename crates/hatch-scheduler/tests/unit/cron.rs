use super::*;
use hatch_core::time::parse_rfc3339;

fn next(expr: &str, after: &str, tz: Tz) -> String {
    CronExpr::parse(expr).unwrap().next_after(&parse_rfc3339(after).unwrap(), &tz).unwrap().to_rfc3339()
}

#[test]
fn fields_and_lists() {
    let sh = chrono_tz::Asia::Shanghai;
    // 08:30 Shanghai = 00:30 UTC.
    assert_eq!(next("30 8 * * *", "2026-11-03T00:00:00Z", sh), "2026-11-03T00:30:00+00:00");
    assert_eq!(next("30 8 * * *", "2026-11-03T00:30:00Z", sh), "2026-11-04T00:30:00+00:00");
    // Every 15 minutes.
    assert_eq!(next("*/15 * * * *", "2026-11-03T00:16:00Z", sh), "2026-11-03T00:30:00+00:00");
    // Weekdays at 09:00 — 2026-11-07 is a Saturday, so the next is Monday 11-09.
    assert_eq!(next("0 9 * * 1-5", "2026-11-06T02:00:00Z", sh), "2026-11-09T01:00:00+00:00");
    // Sunday as 7.
    assert_eq!(next("0 9 * * 7", "2026-11-03T00:00:00Z", sh), "2026-11-08T01:00:00+00:00");
    // Leap day.
    assert_eq!(next("0 0 29 2 *", "2026-03-01T00:00:00Z", chrono_tz::UTC), "2028-02-29T00:00:00+00:00");
}

#[test]
fn dom_or_dow_when_both_restricted() {
    // The 13th, or any Friday: after Tue 2026-11-03 the next is Fri 11-06.
    assert_eq!(next("0 12 13 * 5", "2026-11-03T00:00:00Z", chrono_tz::UTC), "2026-11-06T12:00:00+00:00");
}

#[test]
fn dst_fall_back_fires_once() {
    let ny = chrono_tz::America::New_York;
    // 01:30 on 2026-11-01 happens twice; fire only at the first (05:30 UTC).
    assert_eq!(next("30 1 * * *", "2026-11-01T00:00:00Z", ny), "2026-11-01T05:30:00+00:00");
    // From inside the repeated hour the next firing is the following day.
    assert_eq!(next("30 1 * * *", "2026-11-01T05:30:00Z", ny), "2026-11-02T06:30:00+00:00");
    assert_eq!(next("30 1 * * *", "2026-11-01T06:15:00Z", ny), "2026-11-02T06:30:00+00:00");
}

#[test]
fn rejects_bad_expressions() {
    for bad in ["* * * *", "60 * * * *", "* 24 * * *", "*/0 * * * *", "5-1 * * * *", "a * * * *"] {
        assert!(CronExpr::parse(bad).is_err(), "{bad}");
    }
}
