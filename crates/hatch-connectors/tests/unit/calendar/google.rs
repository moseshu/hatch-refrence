use super::*;
use hatch_core::time::parse_rfc3339;
use serde_json::Value;
use std::sync::Mutex;

/// Canned runner: answers by substring match on the joined argv,
/// and records every call for assertions.
struct CannedRunner {
    responses: Vec<(String, String)>,
    /// Who the helper says is signed in, one answer per check; the last one
    /// stays. Checks are not recorded in `calls`.
    logins: Mutex<Vec<String>>,
    calls: Mutex<Vec<Vec<String>>>,
}

const ME: &str = "alex@corp.example";

impl CannedRunner {
    fn new(responses: Vec<(String, String)>) -> Self {
        CannedRunner {
            responses,
            logins: Mutex::new(vec![ME.into()]),
            calls: Mutex::new(vec![]),
        }
    }

    fn signed_in(mut self, logins: &[&str]) -> Self {
        self.logins = Mutex::new(logins.iter().map(|l| l.to_string()).collect());
        self
    }

    /// The JSON value of the flag's argument in the recorded call.
    fn flag_json(&self, call: usize, flag: &str) -> Value {
        let calls = self.calls.lock().unwrap();
        let argv = &calls[call];
        let i = argv.iter().position(|a| a == flag).unwrap();
        serde_json::from_str(&argv[i + 1]).unwrap()
    }
}

impl CliRunner for CannedRunner {
    fn run(&self, argv: &[String], _timeout: Duration) -> Result<String> {
        let joined = argv.join(" ");
        if joined.contains("calendars get") {
            let mut logins = self.logins.lock().unwrap();
            let who = if logins.len() > 1 { logins.remove(0) } else { logins[0].clone() };
            return Ok(serde_json::json!({"id": who}).to_string());
        }
        self.calls.lock().unwrap().push(argv.to_vec());
        for (pat, resp) in &self.responses {
            if joined.contains(pat.as_str()) {
                return Ok(resp.clone());
            }
        }
        Err(Error::Connector(format!(
            "canned runner: no response for {joined}"
        )))
    }
}

fn event_json() -> String {
    serde_json::json!({
        "id": "google-ev-1",
        "summary": "项目评审会",
        "start": {"dateTime": "2026-11-04T05:00:00Z"},
        "end": {"dateTime": "2026-11-04T06:00:00Z"},
        "location": "3 号会议室",
        "attendees": [{"email": "li.ting@corp.example"}]
    })
    .to_string()
}

fn new_event() -> NewGoogleEvent {
    NewGoogleEvent {
        title: "项目评审会".into(),
        start: parse_rfc3339("2026-11-04T05:00:00Z").unwrap(),
        end: parse_rfc3339("2026-11-04T06:00:00Z").unwrap(),
        location: "3 号会议室".into(),
        attendees: vec!["li.ting@corp.example".into()],
    }
}

#[test]
fn insert_with_attendees_notifies_and_returns_the_google_id() {
    let runner = Arc::new(CannedRunner::new(vec![(
        "events insert".into(),
        event_json(),
    )]));
    let cal = GoogleCalendar::with_runner(ME, runner.clone());
    let ev = cal.insert(&new_event()).unwrap();
    assert_eq!(ev.id, "google-ev-1");
    assert_eq!(ev.title, "项目评审会");
    assert_eq!(ev.attendees, vec!["li.ting@corp.example".to_string()]);
    assert_eq!(ev.location, "3 号会议室");
    let params = runner.flag_json(0, "--params");
    assert_eq!(params["calendarId"], ME);
    assert_eq!(params["sendUpdates"], "all");
    let body = runner.flag_json(0, "--json");
    assert_eq!(body["summary"], "项目评审会");
    assert_eq!(body["start"]["dateTime"], "2026-11-04T05:00:00Z");
    assert_eq!(body["attendees"][0]["email"], "li.ting@corp.example");
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls[0][0], "calendar");
    assert_eq!(calls[0][1], "events");
    assert_eq!(calls[0][2], "insert");
}

#[test]
fn insert_without_attendees_omits_send_updates() {
    let runner = Arc::new(CannedRunner::new(vec![(
        "events insert".into(),
        event_json(),
    )]));
    let cal = GoogleCalendar::with_runner(ME, runner.clone());
    let mut ev = new_event();
    ev.attendees = vec![];
    cal.insert(&ev).unwrap();
    let params = runner.flag_json(0, "--params");
    assert_eq!(params["calendarId"], ME);
    assert!(params.get("sendUpdates").is_none(), "无嘉宾时不得通知");
    let body = runner.flag_json(0, "--json");
    assert!(body.get("attendees").is_none(), "无嘉宾时不发 attendees");
}

#[test]
fn get_and_list_read_back() {
    let runner = Arc::new(CannedRunner::new(vec![
        ("events get".into(), event_json()),
        (
            "events list".into(),
            serde_json::json!({"items": [serde_json::from_str::<Value>(&event_json()).unwrap()]}).to_string(),
        ),
    ]));
    let cal = GoogleCalendar::with_runner(ME, runner.clone());
    let ev = cal.get("google-ev-1").unwrap();
    assert_eq!(ev.id, "google-ev-1");
    let params = runner.flag_json(0, "--params");
    assert_eq!(params["eventId"], "google-ev-1");
    let list = cal
        .list(
            parse_rfc3339("2026-11-04T04:00:00Z").unwrap(),
            parse_rfc3339("2026-11-04T07:00:00Z").unwrap(),
        )
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "google-ev-1");
    let params = runner.flag_json(1, "--params");
    assert_eq!(params["singleEvents"], true);
    assert_eq!(params["timeMin"], "2026-11-04T04:00:00Z");
    assert!(list[0].overlaps(
        &parse_rfc3339("2026-11-04T05:30:00Z").unwrap(),
        &parse_rfc3339("2026-11-04T06:30:00Z").unwrap()
    ));
}

#[test]
fn bad_json_and_missing_id_are_connector_errors() {
    let runner = Arc::new(CannedRunner::new(vec![
        ("events get".into(), "not json at all".into()),
        (
            "events list".into(),
            serde_json::json!({"items": [{"summary": "no id"}]}).to_string(),
        ),
    ]));
    let cal = GoogleCalendar::with_runner(ME, runner.clone());
    assert!(cal.get("x").is_err(), "非 JSON 应报错");
    assert!(
        cal.list(
            parse_rfc3339("2026-11-04T04:00:00Z").unwrap(),
            parse_rfc3339("2026-11-04T07:00:00Z").unwrap()
        )
        .is_err(),
        "没有 id 的事件应报错"
    );
}

#[test]
fn end_before_start_is_refused_before_any_call() {
    let runner = Arc::new(CannedRunner::new(vec![]));
    let cal = GoogleCalendar::with_runner(ME, runner.clone());
    let mut ev = new_event();
    ev.end = ev.start;
    assert!(cal.insert(&ev).is_err());
    assert!(
        runner.calls.lock().unwrap().is_empty(),
        "拒绝前不得调 helper"
    );
}

fn day() -> (Timestamp, Timestamp) {
    (parse_rfc3339("2026-11-04T00:00:00Z").unwrap(), parse_rfc3339("2026-11-05T00:00:00Z").unwrap())
}

/// Signed in as somebody else, or nobody can say as whom: nothing is read and
/// nothing is written, and that is certain.
#[test]
fn nothing_happens_under_another_login() {
    for login in ["sam@corp.example", ""] {
        let responses = ["events insert", "events get", "events list"].map(|c| (c.to_string(), event_json()));
        let runner = Arc::new(CannedRunner::new(responses.to_vec()).signed_in(&[login]));
        let cal = GoogleCalendar::with_runner(ME, runner.clone());
        let (start, end) = day();
        for result in [cal.insert(&new_event()).map(drop), cal.get("x").map(drop), cal.list(start, end).map(drop)] {
            assert!(matches!(result, Err(Error::NotAttempted { .. })), "{login:?}: {result:?}");
        }
        assert!(runner.calls.lock().unwrap().is_empty());
    }
}

fn page(id: &str, next: Option<&str>) -> String {
    let mut event: Value = serde_json::from_str(&event_json()).unwrap();
    event["id"] = id.into();
    let mut page = serde_json::json!({"items": [event]});
    if let Some(next) = next {
        page["nextPageToken"] = next.into();
    }
    page.to_string()
}

#[test]
fn a_list_goes_through_every_page() {
    let runner = Arc::new(CannedRunner::new(vec![
        (r#""pageToken":"p3""#.into(), page("c", None)),
        (r#""pageToken":"p2""#.into(), page("b", Some("p3"))),
        ("events list".into(), page("a", Some("p2"))),
    ]));
    let (start, end) = day();
    let events = GoogleCalendar::with_runner(ME, runner).list(start, end).unwrap();
    assert_eq!(events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
}

/// A list that never ends is an error, not the part that was read.
#[test]
fn a_part_of_the_events_never_passes_for_all_of_them() {
    let runner = Arc::new(CannedRunner::new(vec![("events list".into(), page("a", Some("again")))]));
    let (start, end) = day();
    let e = GoogleCalendar::with_runner(ME, runner.clone()).list(start, end).unwrap_err();
    assert!(e.to_string().contains("不完整"), "{e}");
    assert_eq!(runner.calls.lock().unwrap().len(), 2);
}
