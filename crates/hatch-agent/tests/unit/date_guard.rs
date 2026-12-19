use super::*;
use hatch_core::time::parse_rfc3339;
use serde_json::json;

fn tz() -> Tz {
    chrono_tz::Asia::Shanghai
}

/// Saturday 2026-12-19, 10:00 in Shanghai.
fn saturday() -> Timestamp {
    parse_rfc3339("2026-12-19T10:00:00+08:00").unwrap()
}

fn event(start: &str) -> ToolCall {
    ToolCall {
        id: "c1".into(),
        name: "propose_event".into(),
        arguments: json!({"title": "季度复盘会", "start": start}),
    }
}

fn key(call: &ToolCall) -> (String, String) {
    (call.name.clone(), call.arguments.to_string())
}

fn day(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

#[test]
fn proposed_date_is_the_local_start_date() {
    assert_eq!(proposed_date(&event("2026-12-22 10:00"), &tz()), Some(day("2026-12-22")));
    // 18:00 UTC is already the next day in Shanghai.
    assert_eq!(proposed_date(&event("2026-12-21T18:00:00Z"), &tz()), Some(day("2026-12-22")));
    assert_eq!(proposed_date(&event("next monday"), &tz()), None);
    let mail = ToolCall {
        id: "c2".into(),
        name: "propose_email".into(),
        arguments: json!({"to": ["a@corp.example"], "subject": "下周一", "body": "x"}),
    };
    assert_eq!(proposed_date(&mail, &tz()), None);
}

#[test]
fn a_date_the_user_did_not_name_is_returned_once() {
    let mut guard = DateGuard::default();
    let wrong = event("2026-12-22 10:00");
    let said = ["下周一上午 10 点帮我约陈工开一小时季度复盘会"];
    let refusal = guard
        .check(&wrong, &key(&wrong), 0, &said, &saturday(), &tz())
        .expect("a Tuesday for 下周一 is returned");
    assert!(refusal.starts_with("ERROR: [date_check]"), "{refusal}");
    assert!(refusal.contains("2026-12-22 (周二)"), "{refusal}");
    assert!(refusal.contains("\"下周一\" = 2026-12-21 周一"), "{refusal}");
    // Repeated unchanged in a later step, the model's decision stands.
    assert_eq!(guard.check(&wrong, &key(&wrong), 1, &said, &saturday(), &tz()), None);
}

#[test]
fn a_copy_in_the_same_step_is_returned_too() {
    // The model wrote both calls before it saw the correction.
    let mut guard = DateGuard::default();
    let wrong = event("2026-12-22 10:00");
    let said = ["下周一上午 10 点帮我约陈工开会"];
    assert!(guard.check(&wrong, &key(&wrong), 2, &said, &saturday(), &tz()).is_some());
    assert!(guard.check(&wrong, &key(&wrong), 2, &said, &saturday(), &tz()).is_some());
    assert_eq!(guard.check(&wrong, &key(&wrong), 3, &said, &saturday(), &tz()), None);
}

#[test]
fn a_named_date_passes() {
    let mut guard = DateGuard::default();
    let right = event("2026-12-21 10:00");
    let said = ["下周一上午 10 点帮我约陈工开会"];
    assert_eq!(guard.check(&right, &key(&right), 0, &said, &saturday(), &tz()), None);
}

#[test]
fn a_request_without_dates_is_not_checked() {
    let mut guard = DateGuard::default();
    let any = event("2027-03-01 09:00");
    let said = ["帮我约陈工开个周会"];
    assert_eq!(guard.check(&any, &key(&any), 0, &said, &saturday(), &tz()), None);
}

#[test]
fn answers_to_questions_count_as_named_dates() {
    let mut guard = DateGuard::default();
    let friday = event("2026-12-25 15:00");
    let thursday = event("2026-12-24 15:00");
    let said = ["帮我把评审会改期", "周五 15:00"];
    assert_eq!(guard.check(&friday, &key(&friday), 0, &said, &saturday(), &tz()), None);
    assert!(guard.check(&thursday, &key(&thursday), 0, &said, &saturday(), &tz()).is_some());
}

#[test]
fn every_reading_of_an_ambiguous_phrase_is_accepted() {
    // Monday 2026-12-21: "next Friday" may be 12-25 or 2027-01-01.
    let monday = parse_rfc3339("2026-12-21T09:00:00+08:00").unwrap();
    let said = ["book a review next Friday at 3pm"];
    for start in ["2026-12-25 15:00", "2027-01-01 15:00"] {
        let mut guard = DateGuard::default();
        let call = event(start);
        assert_eq!(guard.check(&call, &key(&call), 0, &said, &monday, &tz()), None, "{start}");
    }
    let mut guard = DateGuard::default();
    let call = event("2026-12-26 15:00");
    assert!(guard.check(&call, &key(&call), 0, &said, &monday, &tz()).is_some());
}
