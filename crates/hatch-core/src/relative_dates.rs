//! Calendar dates that free text names — "下周一", "明天", "12 月 21 日",
//! "next Friday" — resolved against a given today, plus a compact date
//! reference for the model's system prompt.
//!
//! Models misplace relative dates: asked for "下周一" on a Saturday, a
//! model proposed the Tuesday after. The reference spells the coming
//! dates out so the model reads them instead of computing them, and the
//! mentions let the agent check a proposed date against the dates the
//! user actually named.
//!
//! Readings are deliberately inclusive. An expression with more than one
//! common meaning ("next Friday" said on a Monday, "1 月 5 日" said in
//! December) keeps every reading, and a week ("下周") names each of its
//! days, so a check built on these mentions only flags a date the user
//! named in no way at all. Weeks start on Monday.

use chrono::{Datelike, Duration, NaiveDate};
use regex::{Captures, Regex};
use std::sync::OnceLock;

/// Chinese weekday names, Monday first.
pub const WEEKDAYS_ZH: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];

/// `d`'s weekday as `周一` … `周日`.
pub fn weekday_zh(d: NaiveDate) -> &'static str {
    WEEKDAYS_ZH[d.weekday().num_days_from_monday() as usize]
}

/// The Monday of `d`'s week.
pub fn week_monday(d: NaiveDate) -> NaiveDate {
    d - Duration::days(i64::from(d.weekday().num_days_from_monday()))
}

/// The rest of `today`'s week and all of next week, weekday first, e.g.
/// `Date reference (weeks start on Monday): this week 周六 12-19 (today),
/// 周日 12-20; next week 周一 12-21, …, 周日 12-27.` A date in another
/// year than `today` is written in full.
pub fn date_reference(today: NaiveDate) -> String {
    let day = |d: NaiveDate| {
        let date = if d.year() == today.year() {
            d.format("%m-%d").to_string()
        } else {
            d.format("%Y-%m-%d").to_string()
        };
        format!("{} {date}", weekday_zh(d))
    };
    let monday = week_monday(today);
    let this_week: Vec<String> = (0..7)
        .map(|i| monday + Duration::days(i))
        .filter(|d| *d >= today)
        .map(|d| if d == today { format!("{} (today)", day(d)) } else { day(d) })
        .collect();
    let next_week: Vec<String> = (7..14).map(|i| day(monday + Duration::days(i))).collect();
    format!(
        "Date reference (weeks start on Monday): this week {}; next week {}.",
        this_week.join(", "),
        next_week.join(", ")
    )
}

/// One date expression found in a text, with every date it can mean.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DateMention {
    /// The expression as written.
    pub text: String,
    /// Byte range of the expression in the searched text.
    pub start: usize,
    pub end: usize,
    /// Candidate dates, ascending and unique; never empty.
    pub dates: Vec<NaiveDate>,
}

impl DateMention {
    /// Whether `d` is one of the readings.
    pub fn names(&self, d: NaiveDate) -> bool {
        self.dates.binary_search(&d).is_ok()
    }

    /// The readings for a message: `2026-12-21 周一`, `A or B`, or
    /// `first … last` for a span such as a week.
    pub fn describe(&self) -> String {
        let one = |d: &NaiveDate| format!("{} {}", d.format("%Y-%m-%d"), weekday_zh(*d));
        match self.dates.as_slice() {
            [d] => one(d),
            [a, b] => format!("{} or {}", one(a), one(b)),
            [first, .., last] => format!("{} … {}", one(first), one(last)),
            [] => String::new(),
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    /// 今天 / 明天 / 后天 / 昨天 …
    ZhDay,
    /// (下)周末
    ZhWeekend,
    /// (下)周一, 下周, 星期三, 礼拜天 …
    ZhWeek,
    /// 三天后, 两周以后 …
    ZhAfter,
    /// (2026 年)12 月 21 日 / 十二月二十一号
    ZhMonthDay,
    /// 21 号 / 21 日
    ZhBareDay,
    /// 2026-12-21, 2026/12/21, 2026.12.21
    IsoDate,
    /// today / tomorrow / the day after tomorrow …
    EnDay,
    /// (next|this|coming|last) Monday
    EnWeekday,
    /// next week / this weekend …
    EnWeek,
    /// in 3 days / in two weeks
    EnAfter,
    /// December 21(st)(, 2026)
    EnMonthDay,
    /// 21(st) (of) December(, 2026)
    EnDayMonth,
}

const EN_MONTHS: &str =
    "january|february|march|april|may|june|july|august|september|october|november|december|jan|feb|mar|apr|jun|jul|aug|sept|sep|oct|nov|dec";

fn patterns() -> &'static [(Kind, Regex)] {
    static PATTERNS: OnceLock<Vec<(Kind, Regex)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let re = |s: &str| Regex::new(s).expect("static date pattern");
        let cn = "[一二三四五六七八九十]{1,3}";
        vec![
            (
                Kind::ZhDay,
                re("大后天|大前天|后天|前天|明天|明日|明早|明晚|今天|今日|今早|今晚|昨天|昨日|昨晚"),
            ),
            (Kind::ZhWeekend, re("(上个|下个|上|下|本|这个|这)?周末")),
            (
                Kind::ZhWeek,
                // Digits are taken whole so "下周10点" is not read as 下周1.
                re(r"(上上|下下|上个|下个|上|下|本|这个|这)?(?:周|星期|礼拜)([一二三四五六日天]|\d+)?"),
            ),
            (
                Kind::ZhAfter,
                re(r"(\d{1,3}|[一两二三四五六七八九十]{1,3})\s*个?\s*(天|日|周|星期|礼拜)\s*(?:之后|以后|后)"),
            ),
            (
                Kind::ZhMonthDay,
                re(&format!(
                    r"(?:(\d{{4}})\s*年\s*)?(\d{{1,2}}|{cn})\s*月\s*(\d{{1,2}}|{cn})\s*[日号]",
                    cn = cn
                )),
            ),
            (Kind::ZhBareDay, re(r"(\d{1,2})\s*[日号]")),
            (Kind::IsoDate, re(r"(\d{4})[-/.](\d{1,2})[-/.](\d{1,2})")),
            (
                Kind::EnDay,
                re(r"(?i)\b(?:the\s+)?(day\s+after\s+tomorrow|day\s+before\s+yesterday|tomorrow|today|tonight|yesterday)\b"),
            ),
            (
                Kind::EnWeekday,
                re(r"(?i)\b(?:(next|this|coming|last)\s+)?(monday|tuesday|wednesday|thursday|friday|saturday|sunday)\b"),
            ),
            (Kind::EnWeek, re(r"(?i)\b(next|this|last)\s+(week|weekend)\b")),
            (
                Kind::EnAfter,
                re(r"(?i)\bin\s+(\d{1,3}|an?|one|two|three|four|five|six|seven|eight|nine|ten)\s+(days?|weeks?)\b"),
            ),
            (
                Kind::EnMonthDay,
                re(&format!(
                    r"(?i)\b({months})\.?\s+(\d{{1,2}})(?:st|nd|rd|th)?\b(?:,?\s*(\d{{4}})\b)?",
                    months = EN_MONTHS
                )),
            ),
            (
                Kind::EnDayMonth,
                re(&format!(
                    r"(?i)\b(\d{{1,2}})(?:st|nd|rd|th)?\s+(?:of\s+)?({months})\b(?:,?\s*(\d{{4}})\b)?",
                    months = EN_MONTHS
                )),
            ),
        ]
    })
}

/// Every date expression in `text`, in order, resolved against `today`.
/// Overlapping matches keep the longer one; two mentions joined by a
/// range word ("周一到周三", "Monday to Wednesday") become one mention
/// covering every day between them.
pub fn date_mentions(text: &str, today: NaiveDate) -> Vec<DateMention> {
    let mut found: Vec<(DateMention, Option<u32>)> = Vec::new();
    for (kind, re) in patterns() {
        for caps in re.captures_iter(text) {
            let whole = caps.get(0).expect("whole match");
            let start = whole.start();
            // A number after 周 that is no weekday ("下周10点") is not
            // part of the expression.
            let end = match (kind, caps.get(2)) {
                (Kind::ZhWeek, Some(w)) if zh_weekday(w.as_str()).is_none() => w.start(),
                _ => whole.end(),
            };
            let mut dates = resolve(*kind, &caps, text, start, end, today);
            dates.sort();
            dates.dedup();
            if !dates.is_empty() {
                let mention = DateMention { text: text[start..end].to_string(), start, end, dates };
                found.push((mention, bare_weekday_of(*kind, &caps)));
            }
        }
    }
    found.sort_by(|(a, _), (b, _)| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    let mut kept: Vec<(DateMention, Option<u32>)> = Vec::new();
    for m in found {
        if kept.last().is_some_and(|(k, _)| m.0.start < k.end) {
            continue;
        }
        kept.push(m);
    }
    join_ranges(text, kept)
}

/// The weekday of a weekday named without a week ("周三", "Wednesday").
/// Ending a range, it falls in the range's own week rather than the
/// coming one: "下周一到周三" ends on the Wednesday after that Monday.
fn bare_weekday_of(kind: Kind, c: &Captures) -> Option<u32> {
    let qualified = c.get(1).is_some();
    let weekday = c.get(2).map(|m| m.as_str().to_lowercase());
    match kind {
        Kind::ZhWeek if !qualified => weekday.as_deref().and_then(zh_weekday),
        Kind::EnWeekday if !qualified => weekday.as_deref().and_then(en_weekday),
        _ => None,
    }
}

const RANGE_WORDS: [&str; 12] =
    ["到", "至", "-", "–", "—", "~", "～", "to", "through", "thru", "until", "till"];

/// The longest span a range may cover; longer ones are left as two mentions.
const MAX_RANGE_DAYS: i64 = 31;

fn join_ranges(text: &str, mentions: Vec<(DateMention, Option<u32>)>) -> Vec<DateMention> {
    let mut out: Vec<DateMention> = Vec::new();
    for (m, bare_weekday) in mentions {
        if let Some(prev) = out.last_mut() {
            let between = text[prev.end..m.start].trim().to_lowercase();
            if RANGE_WORDS.contains(&between.as_str()) {
                let from = prev.dates[0];
                let to = match bare_weekday {
                    Some(w) => Some(on_or_after(from, w)),
                    None => m.dates.iter().copied().filter(|d| *d >= from).min(),
                };
                if let Some(to) = to {
                    let span = (to - from).num_days();
                    if span <= MAX_RANGE_DAYS {
                        let mut dates: Vec<NaiveDate> =
                            (0..=span).map(|i| from + Duration::days(i)).collect();
                        dates.extend(prev.dates.iter().copied());
                        if bare_weekday.is_none() {
                            dates.extend(m.dates.iter().copied());
                        }
                        dates.sort();
                        dates.dedup();
                        prev.text = text[prev.start..m.end].to_string();
                        prev.end = m.end;
                        prev.dates = dates;
                        continue;
                    }
                }
            }
        }
        out.push(m);
    }
    out
}

fn resolve(kind: Kind, c: &Captures, text: &str, start: usize, end: usize, today: NaiveDate) -> Vec<NaiveDate> {
    let group = |i: usize| c.get(i).map(|m| m.as_str());
    let lower = |i: usize| group(i).map(str::to_lowercase);
    let monday = week_monday(today);
    let days = |n: i64| today + Duration::days(n);
    match kind {
        Kind::ZhDay => {
            let word = group(0).unwrap_or_default();
            let offset = match word {
                "大后天" => 3,
                "后天" => 2,
                "大前天" => -3,
                "前天" => -2,
                w if w.starts_with('明') => 1,
                w if w.starts_with('今') => 0,
                _ => -1,
            };
            vec![days(offset)]
        }
        Kind::ZhWeekend => {
            let first = monday + Duration::days(7 * zh_week_offset(group(1)));
            vec![first + Duration::days(5), first + Duration::days(6)]
        }
        Kind::ZhWeek => {
            let weekday = group(2).and_then(zh_weekday);
            match (group(1), weekday) {
                (None, None) => Vec::new(),
                (None, Some(w)) => bare_weekday(today, w),
                (Some(q), None) => week_days(monday + Duration::days(7 * zh_week_offset(Some(q)))),
                (Some(q), Some(w)) => {
                    let week = monday + Duration::days(7 * zh_week_offset(Some(q)));
                    if clock_follows(text, end) {
                        // "下周三点" may be 下周三 or 下周 at three o'clock.
                        week_days(week)
                    } else {
                        vec![week + Duration::days(i64::from(w))]
                    }
                }
            }
        }
        Kind::ZhAfter => {
            let Some(n) = group(1).and_then(cn_number).filter(|n| *n <= 999) else {
                return Vec::new();
            };
            match group(2) {
                Some("天") | Some("日") => vec![days(i64::from(n))],
                _ => week_days(week_monday(days(7 * i64::from(n)))),
            }
        }
        Kind::ZhMonthDay => {
            let year = group(1).and_then(|y| y.parse::<i32>().ok());
            match (group(2).and_then(cn_number), group(3).and_then(cn_number)) {
                (Some(m), Some(d)) => month_day(today, year, m, d),
                _ => Vec::new(),
            }
        }
        Kind::ZhBareDay => {
            let Some(d) = group(1).and_then(|d| d.parse::<u32>().ok()) else {
                return Vec::new();
            };
            if !bare_day_context(text, start, end) {
                return Vec::new();
            }
            let prefix = text[..start].trim_end();
            if prefix.ends_with("下个月") || prefix.ends_with("下月") {
                let (y, m) = next_month(today);
                NaiveDate::from_ymd_opt(y, m, d).into_iter().collect()
            } else if ["这个月", "本月", "这月"].iter().any(|p| prefix.ends_with(p)) {
                NaiveDate::from_ymd_opt(today.year(), today.month(), d).into_iter().collect()
            } else {
                bare_day(today, d)
            }
        }
        Kind::IsoDate => {
            let num = |i: usize| group(i).and_then(|s| s.parse::<u32>().ok());
            match (group(1).and_then(|y| y.parse::<i32>().ok()), num(2), num(3)) {
                (Some(y), Some(m), Some(d)) => NaiveDate::from_ymd_opt(y, m, d).into_iter().collect(),
                _ => Vec::new(),
            }
        }
        Kind::EnDay => {
            let word = lower(1).unwrap_or_default();
            let offset = if word.contains("after") {
                2
            } else if word.contains("before") {
                -2
            } else if word == "tomorrow" {
                1
            } else if word == "yesterday" {
                -1
            } else {
                0
            };
            vec![days(offset)]
        }
        Kind::EnWeekday => {
            let Some(w) = lower(2).as_deref().and_then(en_weekday) else {
                return Vec::new();
            };
            let this_week = monday + Duration::days(i64::from(w));
            match lower(1).as_deref() {
                None => bare_weekday(today, w),
                Some("next") => vec![next_after(today, w), this_week + Duration::days(7)],
                Some("coming") => vec![next_after(today, w)],
                Some("this") => vec![this_week, on_or_after(today, w)],
                _ => vec![last_before(today, w), this_week - Duration::days(7)],
            }
        }
        Kind::EnWeek => {
            let qualifier = lower(1).unwrap_or_default();
            let weekend = lower(2).is_some_and(|u| u == "weekend");
            let offset = match qualifier.as_str() {
                "next" => 1,
                "last" => -1,
                _ => 0,
            };
            let first = monday + Duration::days(7 * offset);
            if !weekend {
                week_days(first)
            } else if offset == 1 {
                // "Next weekend" is this coming weekend to some people.
                [monday, first]
                    .iter()
                    .flat_map(|m| [*m + Duration::days(5), *m + Duration::days(6)])
                    .collect()
            } else {
                vec![first + Duration::days(5), first + Duration::days(6)]
            }
        }
        Kind::EnAfter => {
            let Some(n) = lower(1).as_deref().and_then(en_number).filter(|n| *n <= 999) else {
                return Vec::new();
            };
            if lower(2).is_some_and(|u| u.starts_with("day")) {
                vec![days(i64::from(n))]
            } else {
                week_days(week_monday(days(7 * i64::from(n))))
            }
        }
        Kind::EnMonthDay | Kind::EnDayMonth => {
            let (month, day) = match kind {
                Kind::EnMonthDay => (lower(1), group(2)),
                _ => (lower(2), group(1)),
            };
            let year = group(3).and_then(|y| y.parse::<i32>().ok());
            match (month.as_deref().and_then(en_month), day.and_then(|d| d.parse::<u32>().ok())) {
                (Some(m), Some(d)) => month_day(today, year, m, d),
                _ => Vec::new(),
            }
        }
    }
}

fn zh_week_offset(qualifier: Option<&str>) -> i64 {
    match qualifier {
        Some("上上") => -2,
        Some("上") | Some("上个") => -1,
        Some("下") | Some("下个") => 1,
        Some("下下") => 2,
        _ => 0,
    }
}

/// Monday = 0 … Sunday = 6.
fn zh_weekday(s: &str) -> Option<u32> {
    match s {
        "一" | "1" => Some(0),
        "二" | "2" => Some(1),
        "三" | "3" => Some(2),
        "四" | "4" => Some(3),
        "五" | "5" => Some(4),
        "六" | "6" => Some(5),
        "日" | "天" | "7" => Some(6),
        _ => None,
    }
}

fn en_weekday(s: &str) -> Option<u32> {
    ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"]
        .iter()
        .position(|w| *w == s)
        .map(|i| i as u32)
}

fn en_month(s: &str) -> Option<u32> {
    let prefix: String = s.chars().take(3).collect();
    ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"]
        .iter()
        .position(|m| *m == prefix)
        .map(|i| i as u32 + 1)
}

fn en_number(s: &str) -> Option<u32> {
    if let Ok(n) = s.parse::<u32>() {
        return Some(n);
    }
    let words = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
    match s {
        "a" | "an" => Some(1),
        _ => words.iter().position(|w| *w == s).map(|i| i as u32 + 1),
    }
}

fn cn_digit(c: char) -> Option<u32> {
    match c {
        '零' | '〇' => Some(0),
        '一' => Some(1),
        '二' | '两' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        _ => None,
    }
}

/// Arabic digits, or a Chinese numeral up to 99 (`三`, `十二`, `二十一`).
fn cn_number(s: &str) -> Option<u32> {
    let s = s.trim();
    if let Ok(n) = s.parse::<u32>() {
        return Some(n);
    }
    let chars: Vec<char> = s.chars().collect();
    match chars.as_slice() {
        ['十'] => Some(10),
        ['十', d] => Some(10 + cn_digit(*d)?),
        [t, '十'] => Some(cn_digit(*t)? * 10),
        [t, '十', d] => Some(cn_digit(*t)? * 10 + cn_digit(*d)?),
        [d] => cn_digit(*d),
        _ => None,
    }
}

fn week_days(monday: NaiveDate) -> Vec<NaiveDate> {
    (0..7).map(|i| monday + Duration::days(i)).collect()
}

fn weekday_index(d: NaiveDate) -> i64 {
    i64::from(d.weekday().num_days_from_monday())
}

/// The first day with weekday `w` on or after `today`.
fn on_or_after(today: NaiveDate, w: u32) -> NaiveDate {
    today + Duration::days((i64::from(w) - weekday_index(today)).rem_euclid(7))
}

/// The first day with weekday `w` strictly after `today`.
fn next_after(today: NaiveDate, w: u32) -> NaiveDate {
    on_or_after(today + Duration::days(1), w)
}

/// The last day with weekday `w` strictly before `today`.
fn last_before(today: NaiveDate, w: u32) -> NaiveDate {
    let back = (weekday_index(today) - i64::from(w)).rem_euclid(7);
    today - Duration::days(if back == 0 { 7 } else { back })
}

/// A weekday with no week named: the next one, or today and a week from
/// today when today is that weekday.
fn bare_weekday(today: NaiveDate, w: u32) -> Vec<NaiveDate> {
    let d = on_or_after(today, w);
    if d == today {
        vec![d, d + Duration::days(7)]
    } else {
        vec![d]
    }
}

/// A month and day: in `year` when given; otherwise this year's, plus
/// next year's when this year's has passed.
fn month_day(today: NaiveDate, year: Option<i32>, m: u32, d: u32) -> Vec<NaiveDate> {
    if let Some(y) = year {
        return NaiveDate::from_ymd_opt(y, m, d).into_iter().collect();
    }
    let next = NaiveDate::from_ymd_opt(today.year() + 1, m, d);
    match NaiveDate::from_ymd_opt(today.year(), m, d) {
        Some(this) if this >= today => vec![this],
        Some(this) => std::iter::once(this).chain(next).collect(),
        None => next.into_iter().collect(),
    }
}

/// A day of the month: this month's, plus next month's when this
/// month's has passed.
fn bare_day(today: NaiveDate, d: u32) -> Vec<NaiveDate> {
    let (y, m) = next_month(today);
    let next = NaiveDate::from_ymd_opt(y, m, d);
    match NaiveDate::from_ymd_opt(today.year(), today.month(), d) {
        Some(this) if this >= today => vec![this],
        Some(this) => std::iter::once(this).chain(next).collect(),
        None => next.into_iter().collect(),
    }
}

/// Year and month of the month after `today`'s.
fn next_month(today: NaiveDate) -> (i32, u32) {
    if today.month() == 12 {
        (today.year() + 1, 1)
    } else {
        (today.year(), today.month() + 1)
    }
}

/// Whether a clock time continues right at `end` ("三点", "3:30"), so
/// a weekday numeral before it may be the hour instead.
fn clock_follows(text: &str, end: usize) -> bool {
    text[end..].starts_with(|c| matches!(c, '点' | ':' | '：'))
}

/// Characters that, right after `N号`, make it a number rather than a
/// date: a room, a line, a seat, an item count.
const NOT_A_DAY_AFTER: &str = "楼线房室门厅座位窗桌柜床车机口馆仓库店站台码箱元件个人包货";

/// Whether a bare `N号` / `N日` reads as a day of the month here.
fn bare_day_context(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].trim_end().chars().next_back();
    if before.is_some_and(|c| c.is_ascii_digit() || c == '第' || c == '.') {
        return false;
    }
    let after = text[end..].trim_start();
    if after.starts_with("会议室") || after.starts_with("会客室") {
        return false;
    }
    !after.chars().next().is_some_and(|c| NOT_A_DAY_AFTER.contains(c))
}

#[cfg(test)]
#[path = "../tests/unit/relative_dates.rs"]
mod tests;
