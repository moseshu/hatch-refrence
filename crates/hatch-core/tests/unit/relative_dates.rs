use super::*;

fn d(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn days(list: &[&str]) -> Vec<NaiveDate> {
    list.iter().map(|s| d(s)).collect()
}

/// The dates of the only mention in `text`, resolved against `today`.
fn only(text: &str, today: &str) -> Vec<NaiveDate> {
    let found = date_mentions(text, d(today));
    assert_eq!(found.len(), 1, "{text}: {found:?}");
    found[0].dates.clone()
}

// 2026-12-19 is a Saturday; its week runs 12-14 … 12-20.
const SAT: &str = "2026-12-19";
// 2026-12-21 is a Monday.
const MON: &str = "2026-12-21";

#[test]
fn reference_lists_the_rest_of_this_week_and_all_of_next_week() {
    assert_eq!(
        date_reference(d(SAT)),
        "Date reference (weeks start on Monday): this week 周六 12-19 (today), 周日 12-20; \
         next week 周一 12-21, 周二 12-22, 周三 12-23, 周四 12-24, 周五 12-25, 周六 12-26, 周日 12-27."
    );
}

#[test]
fn reference_writes_dates_of_another_year_in_full() {
    let r = date_reference(d("2026-12-30"));
    assert!(r.contains("this week 周三 12-30 (today), 周四 12-31, 周五 2027-01-01"), "{r}");
    assert!(r.contains("next week 周一 2027-01-04"), "{r}");
}

#[test]
fn next_week_weekday_on_a_saturday_is_the_coming_monday() {
    // The live failure: asked on a Saturday for 下周一, a model proposed
    // the Tuesday after. 下周一 is the Monday of the next Monday-first week.
    assert_eq!(only("下周一上午 10 点帮我约陈工开会", SAT), days(&["2026-12-21"]));
    assert_eq!(only("下个星期三", SAT), days(&["2026-12-23"]));
    assert_eq!(only("下下周一", SAT), days(&["2026-12-28"]));
    assert_eq!(only("这周三", SAT), days(&["2026-12-16"]));
    assert_eq!(only("上周五", SAT), days(&["2026-12-11"]));
    assert_eq!(only("下周一", MON), days(&["2026-12-28"]));
}

#[test]
fn relative_days() {
    assert_eq!(only("明天下午三点", SAT), days(&["2026-12-20"]));
    assert_eq!(only("后天", SAT), days(&["2026-12-21"]));
    assert_eq!(only("大后天", SAT), days(&["2026-12-22"]));
    assert_eq!(only("今晚七点", SAT), days(&["2026-12-19"]));
    assert_eq!(only("昨天", SAT), days(&["2026-12-18"]));
    assert_eq!(only("三天后", SAT), days(&["2026-12-22"]));
    assert_eq!(only("10 天以后", SAT), days(&["2026-12-29"]));
}

#[test]
fn a_bare_weekday_is_the_next_one_or_today() {
    assert_eq!(only("周一", SAT), days(&["2026-12-21"]));
    assert_eq!(only("星期天", SAT), days(&["2026-12-20"]));
    // Said on that weekday it may mean today or a week from today.
    assert_eq!(only("礼拜六", SAT), days(&["2026-12-19", "2026-12-26"]));
}

#[test]
fn weeks_and_weekends_name_each_of_their_days() {
    assert_eq!(
        only("下周找时间", SAT),
        days(&["2026-12-21", "2026-12-22", "2026-12-23", "2026-12-24", "2026-12-25", "2026-12-26", "2026-12-27"])
    );
    assert_eq!(only("这周末", SAT), days(&["2026-12-19", "2026-12-20"]));
    assert_eq!(only("下周末", SAT), days(&["2026-12-26", "2026-12-27"]));
    let two_weeks = only("两周后", SAT);
    assert_eq!(two_weeks.first(), Some(&d("2026-12-28")));
    assert_eq!(two_weeks.last(), Some(&d("2027-01-03")));
}

#[test]
fn month_and_day() {
    assert_eq!(only("12 月 21 日", SAT), days(&["2026-12-21"]));
    assert_eq!(only("十二月二十一号", SAT), days(&["2026-12-21"]));
    assert_eq!(only("2027 年 1 月 5 日", SAT), days(&["2027-01-05"]));
    // Already past this year: next year's is a reading too.
    assert_eq!(only("1 月 5 日", SAT), days(&["2026-01-05", "2027-01-05"]));
    assert_eq!(only("2026-12-22 10:00", SAT), days(&["2026-12-22"]));
    assert_eq!(only("2026/12/22", SAT), days(&["2026-12-22"]));
}

#[test]
fn a_bare_day_of_the_month() {
    assert_eq!(only("21 号上午", SAT), days(&["2026-12-21"]));
    assert_eq!(only("15号", SAT), days(&["2026-12-15", "2027-01-15"]));
    assert_eq!(only("下个月 5 号", SAT), days(&["2027-01-05"]));
    assert_eq!(only("本月 30 号", SAT), days(&["2026-12-30"]));
}

#[test]
fn numbers_that_are_not_days_are_not_mentions() {
    for text in [
        "把周报发给张总",
        "帮我建个周会并确认",
        "发邮件给周总",
        "在 3 号会议室",
        "去 5 号楼",
        "第 2 号方案",
        "订 2 号线旁边的餐厅",
        "May I ask a question?",
        "a 1/2 hour slot",
    ] {
        assert!(date_mentions(text, d(SAT)).is_empty(), "{text}: {:?}", date_mentions(text, d(SAT)));
    }
}

#[test]
fn english_expressions() {
    assert_eq!(only("tomorrow at 3pm", SAT), days(&["2026-12-20"]));
    assert_eq!(only("the day after tomorrow", SAT), days(&["2026-12-21"]));
    assert_eq!(only("next Monday", SAT), days(&["2026-12-21"]));
    // On a Monday "next Friday" is read both ways.
    assert_eq!(only("next Friday", MON), days(&["2026-12-25", "2027-01-01"]));
    assert_eq!(only("this Friday", MON), days(&["2026-12-25"]));
    assert_eq!(only("Thursday", MON), days(&["2026-12-24"]));
    assert_eq!(only("December 21st", SAT), days(&["2026-12-21"]));
    assert_eq!(only("21 December 2026", SAT), days(&["2026-12-21"]));
    assert_eq!(only("Jan. 5, 2027", SAT), days(&["2027-01-05"]));
    assert_eq!(only("in 3 days", SAT), days(&["2026-12-22"]));
    assert_eq!(only("next week", SAT).len(), 7);
}

#[test]
fn ranges_cover_every_day_between() {
    assert_eq!(only("周一到周三出差", SAT), days(&["2026-12-21", "2026-12-22", "2026-12-23"]));
    assert_eq!(only("Monday to Wednesday", SAT), days(&["2026-12-21", "2026-12-22", "2026-12-23"]));
    // Not joined: two separate days.
    assert_eq!(date_mentions("周一和周三各一次", d(SAT)).len(), 2);
}

#[test]
fn a_bare_weekday_ending_a_range_falls_in_the_range_week() {
    // Monday 2026-12-14: 下周一到周三 is 12-21 … 12-23, not 12-16.
    let monday = "2026-12-14";
    assert_eq!(only("下周一到周三出差", monday), days(&["2026-12-21", "2026-12-22", "2026-12-23"]));
    assert_eq!(only("下周二至周五", monday).len(), 4);
    assert_eq!(only("下周一到周一", monday), days(&["2026-12-21"]));
    // A start later in the week than the end runs into the next week.
    assert_eq!(only("周五到周一", SAT), days(&["2026-12-25", "2026-12-26", "2026-12-27", "2026-12-28"]));
    assert_eq!(
        only("December 21 to Wednesday", monday),
        days(&["2026-12-21", "2026-12-22", "2026-12-23"])
    );
}

#[test]
fn a_clock_time_after_a_week_is_not_a_weekday() {
    // 下周10点: the 1 belongs to the hour, so the mention is the week.
    let found = date_mentions("下周10点找个时间开会", d(SAT));
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].text, "下周");
    assert_eq!(found[0].dates.len(), 7);
    assert!(found[0].names(d("2026-12-22")));
    // No week named: no mention at all.
    assert!(date_mentions("周10点前交", d(SAT)).is_empty());
    // A weekday then the hour still reads as the weekday.
    assert_eq!(only("下周一10点", SAT), days(&["2026-12-21"]));
    assert_eq!(only("下周2 10:00", SAT), days(&["2026-12-22"]));
    // 下周三点 may be 下周三 or three o'clock next week: the whole week.
    assert_eq!(only("下周三点开会", SAT).len(), 7);
    assert_eq!(only("下周3:30开会", SAT).len(), 7);
}

#[test]
fn a_weekday_and_its_date_are_two_mentions_of_one_day() {
    let found = date_mentions("下周一（12 月 21 日）上午", d(SAT));
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|m| m.dates == days(&["2026-12-21"])), "{found:?}");
    assert_eq!(found[0].text, "下周一");
}

#[test]
fn describe_and_names() {
    let one = &date_mentions("下周一", d(SAT))[0];
    assert_eq!(one.describe(), "2026-12-21 周一");
    assert!(one.names(d("2026-12-21")));
    assert!(!one.names(d("2026-12-22")));
    let two = &date_mentions("next Friday", d(MON))[0];
    assert_eq!(two.describe(), "2026-12-25 周五 or 2027-01-01 周五");
    let week = &date_mentions("下周", d(SAT))[0];
    assert_eq!(week.describe(), "2026-12-21 周一 … 2026-12-27 周日");
}
