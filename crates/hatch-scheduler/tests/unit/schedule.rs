use super::*;

fn ts(s: &str) -> Timestamp {
    parse_rfc3339(s).unwrap()
}

fn next(s: &str, after: &str, tz: Tz) -> String {
    let anchor = ts("2026-11-03T00:00:00Z");
    Schedule::parse(s).unwrap().next_after(&ts(after), &anchor, &tz).map(|t| t.to_rfc3339()).unwrap_or_default()
}

#[test]
fn parse_and_display_round_trip() {
    for s in ["daily 08:30", "weekly MON,WED 09:00", "every 30m", "every 2h", "once 2026-11-05T01:00:00Z", "cron 0 9 * * 1-5"] {
        assert_eq!(Schedule::parse(s).unwrap().to_string(), s);
    }
    assert_eq!(Schedule::parse("0 9 * * 1-5").unwrap().to_string(), "cron 0 9 * * 1-5");
    assert_eq!(Schedule::parse("weekly wed,mon 09:00").unwrap().to_string(), "weekly MON,WED 09:00");
    for bad in ["every 1m", "every 10s", "daily 25:00", "weekly XYZ 09:00", "hourly", "once tomorrow"] {
        assert!(Schedule::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn shanghai_daily_and_weekly() {
    let sh = chrono_tz::Asia::Shanghai;
    assert_eq!(next("daily 08:30", "2026-11-03T00:00:00Z", sh), "2026-11-03T00:30:00+00:00");
    assert_eq!(next("daily 08:30", "2026-11-03T00:30:00Z", sh), "2026-11-04T00:30:00+00:00");
    // 2026-11-03 is a Tuesday: next MON/WED 09:00 is Wednesday.
    assert_eq!(next("weekly MON,WED 09:00", "2026-11-03T02:00:00Z", sh), "2026-11-04T01:00:00+00:00");
}

#[test]
fn interval_counts_from_anchor_in_real_time() {
    let sh = chrono_tz::Asia::Shanghai;
    assert_eq!(next("every 30m", "2026-11-03T00:10:00Z", sh), "2026-11-03T00:30:00+00:00");
    assert_eq!(next("every 30m", "2026-11-03T00:30:00Z", sh), "2026-11-03T01:00:00+00:00");
    assert_eq!(next("every 2h", "2026-11-02T00:00:00Z", sh), "2026-11-03T00:00:00+00:00");
    // Across the New York fall-back the interval stays 30 real minutes.
    let ny = chrono_tz::America::New_York;
    assert_eq!(next("every 30m", "2026-11-03T05:45:00Z", ny), "2026-11-03T06:00:00+00:00");
}

#[test]
fn dst_daily_fires_once_on_fall_back_and_shifts_on_spring_forward() {
    let ny = chrono_tz::America::New_York;
    let s = Schedule::parse("daily 01:30").unwrap();
    let anchor = ts("2026-10-30T00:00:00Z");
    let (fired, capped) = s.firings_between(&ts("2026-10-31T05:30:00Z"), &ts("2026-11-02T23:00:00Z"), &anchor, &ny, 100);
    assert!(!capped);
    let got: Vec<String> = fired.iter().map(|t| t.to_rfc3339()).collect();
    // Oct 31 (EDT), Nov 1 once (first 01:30, EDT), Nov 2 (EST).
    assert_eq!(got, ["2026-10-31T05:30:00+00:00", "2026-11-01T05:30:00+00:00", "2026-11-02T06:30:00+00:00"]);
    // 02:30 does not exist on 2026-03-08: it runs at 03:00 EDT (07:00 UTC).
    assert_eq!(next("daily 02:30", "2026-03-08T00:00:00Z", ny), "2026-03-08T07:00:00+00:00");
    assert_eq!(next("daily 02:30", "2026-03-08T07:00:00Z", ny), "2026-03-09T06:30:00+00:00");
}

#[test]
fn once_fires_a_single_time() {
    let sh = chrono_tz::Asia::Shanghai;
    assert_eq!(next("once 2026-11-05T01:00:00Z", "2026-11-03T00:00:00Z", sh), "2026-11-05T01:00:00+00:00");
    assert_eq!(next("once 2026-11-05T01:00:00Z", "2026-11-05T01:00:00Z", sh), "");
}
