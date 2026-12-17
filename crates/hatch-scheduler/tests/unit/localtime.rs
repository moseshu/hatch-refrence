use super::*;
use chrono::NaiveDate;

fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
    NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, 0).unwrap()
}

#[test]
fn gap_moves_forward_and_overlap_takes_the_earlier_instant() {
    let ny = chrono_tz::America::New_York;
    // 2026-03-08 02:30 does not exist in New York (02:00 → 03:00 EDT = 07:00 UTC).
    assert_eq!(resolve(&ny, at(2026, 3, 8, 2, 30)).to_rfc3339(), "2026-03-08T07:00:00+00:00");
    // 2026-11-01 01:30 happens twice; the first is EDT (05:30 UTC).
    assert_eq!(resolve(&ny, at(2026, 11, 1, 1, 30)).to_rfc3339(), "2026-11-01T05:30:00+00:00");
    let sh = chrono_tz::Asia::Shanghai;
    assert_eq!(resolve(&sh, at(2026, 11, 3, 8, 30)).to_rfc3339(), "2026-11-03T00:30:00+00:00");
}
