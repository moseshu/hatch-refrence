//! Mapping wall-clock times to instants across DST transitions.
//!
//! * A wall time that occurs twice (clocks fall back) maps to its **earlier**
//!   instance, so a daily job fires once, not twice.
//! * A wall time that does not exist (clocks spring forward) is moved forward
//!   to the first wall time that exists after the gap (02:30 → 03:00 when
//!   clocks jump from 02:00 to 03:00).

use chrono::{Duration, LocalResult, NaiveDateTime, TimeZone};
use chrono_tz::Tz;
use hatch_core::time::Timestamp;

/// Longest DST gap we search across (no real zone exceeds this).
const MAX_GAP_MINUTES: i64 = 180;

pub fn resolve(tz: &Tz, naive: NaiveDateTime) -> Timestamp {
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(t) => t.with_timezone(&chrono::Utc),
        LocalResult::Ambiguous(early, _) => early.with_timezone(&chrono::Utc),
        LocalResult::None => {
            for m in 1..=MAX_GAP_MINUTES {
                let probe = naive + Duration::minutes(m);
                match tz.from_local_datetime(&probe) {
                    LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => return t.with_timezone(&chrono::Utc),
                    LocalResult::None => continue,
                }
            }
            // Unreachable for real zones; fall back to reading the wall time as UTC.
            chrono::Utc.from_utc_datetime(&naive)
        }
    }
}

/// Wall-clock time of `ts` in `tz`.
pub fn local(tz: &Tz, ts: &Timestamp) -> NaiveDateTime {
    ts.with_timezone(tz).naive_local()
}

#[cfg(test)]
#[path = "../tests/unit/localtime.rs"]
mod tests;
