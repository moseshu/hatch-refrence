use super::*;

#[test]
fn tokens_resolve_against_the_base() {
    let tue = NaiveDate::from_ymd_opt(2026, 11, 10).unwrap();
    assert_eq!(render("{{date+1}}", tue).unwrap(), "2026-11-11");
    assert_eq!(render("{{date-1}}", tue).unwrap(), "2026-11-09");
    assert_eq!(render("{{md+1}}", tue).unwrap(), "11 月 11 日");
    assert_eq!(render("约{{wd+2}}，就是明天{{wd+1}}", tue).unwrap(), "约周四，就是明天周三");
    assert_eq!(render("{{wd_en+2}}", tue).unwrap(), "Thursday");
    assert_eq!(render("{{nextweek+0}}T10:00", tue).unwrap(), "2026-11-16T10:00");
    assert_eq!(render("{{nextweek+4}}", tue).unwrap(), "2026-11-20");
    assert_eq!(render("no tokens", tue).unwrap(), "no tokens");
    assert!(render("{{bogus+1}}", tue).is_err());
}

#[test]
fn next_monday_from_every_weekday() {
    let mon = NaiveDate::from_ymd_opt(2026, 11, 9).unwrap();
    for i in 0..7 {
        assert_eq!(next_monday(mon + Duration::days(i)), NaiveDate::from_ymd_opt(2026, 11, 16).unwrap());
    }
}
