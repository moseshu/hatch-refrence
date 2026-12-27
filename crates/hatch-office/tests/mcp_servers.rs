//! The mail and calendar MCP servers: what they offer, what they refuse and
//! how they report an outcome.

use hatch_connectors::mail::fixture::{FixtureMail, FixtureMailbox};
use hatch_connectors::{CalendarRepo, Event, GoogleCalendarWriter, GoogleEvent, MailSender, MailSource, NewGoogleEvent, OutgoingMail, ParsedMail};
use hatch_core::time::{now, Timestamp};
use hatch_core::{Error, Result};
use hatch_mcp::{Client, McpServerConfig};
use hatch_office::mcp::calendar::{import_events, CalendarService, Store};
use hatch_office::mcp::mail::{MailService, Outgoing};
use hatch_office::mcp::{serve, Service};
use hatch_store::Db;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const ALEX: &str = "alex@corp.example";

/// One request answered through the wire format.
fn ask(service: &dyn Service, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let mut out = Vec::new();
    serve(service, line.as_bytes(), &mut out).unwrap();
    serde_json::from_slice(&out).unwrap()
}

fn call(service: &dyn Service, tool: &str, args: Value) -> Value {
    ask(service, "tools/call", json!({"name": tool, "arguments": args}))["result"].take()
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

fn offered(service: &dyn Service) -> Vec<String> {
    let tools = ask(service, "tools/list", json!({}))["result"]["tools"].take();
    tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
}

/// A mailbox holding `mails`; `None` cannot be reached.
struct Inbox(Option<Vec<ParsedMail>>);

impl MailSource for Inbox {
    fn account(&self) -> String {
        ALEX.into()
    }
    fn fetch_new(&mut self, _: Option<u32>, _: usize) -> Result<Vec<ParsedMail>> {
        self.0.clone().ok_or_else(|| Error::Connector("down".into()))
    }
}

/// Answers each send with the next scripted result.
#[derive(Default)]
struct Script {
    replies: Mutex<Vec<Result<String>>>,
    sent: Mutex<Vec<OutgoingMail>>,
}

struct Sender(Arc<Script>);

impl MailSender for Sender {
    fn send(&self, mail: &OutgoingMail) -> Result<String> {
        self.0.sent.lock().unwrap().push(mail.clone());
        self.0.replies.lock().unwrap().remove(0)
    }
}

fn mailbox(inbox: Option<Vec<ParsedMail>>, sender: Option<(Arc<Script>, bool)>) -> MailService {
    MailService {
        db: Db::open_in_memory().unwrap(),
        account: ALEX.into(),
        tz: chrono_tz::UTC,
        source: Mutex::new(Box::new(Inbox(inbox))),
        outgoing: sender.map(|(script, errors_are_final)| Outgoing {
            sender: Box::new(Sender(script)),
            readable: false,
            replies: true,
            errors_are_final,
            helper: None,
        }),
    }
}

fn calendar(allow_write: bool) -> CalendarService {
    CalendarService { db: Db::open_in_memory().unwrap(), tz: chrono_tz::UTC, store: Store::Local, allow_write }
}

#[test]
fn nothing_that_changes_an_account_is_offered_by_default() {
    let mail = mailbox(Some(vec![]), None);
    assert_eq!(offered(&mail), ["search_mail", "read_mail"]);
    let events = calendar(false);
    assert_eq!(offered(&events), ["list_events", "free_slots"]);
    for (service, tool) in [(&mail as &dyn Service, "send_mail"), (&events as &dyn Service, "create_event")] {
        let reply = ask(service, "tools/call", json!({"name": tool, "arguments": {}}));
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
    assert_eq!(offered(&mailbox(Some(vec![]), Some((Arc::default(), true)))), ["search_mail", "read_mail", "send_mail"]);
    assert_eq!(offered(&calendar(true)), ["list_events", "free_slots", "create_event"]);
}

/// Sent, uncertain and failed are three different things, and only the last
/// one may simply be tried again.
#[test]
fn an_identical_mail_is_not_sent_again_by_accident() {
    let mail = json!({"to": ["sam@corp.example"], "subject": "周报", "body": "见附件"});
    let mut again = mail.clone();
    again["send_again"] = json!(true);
    type Reply = fn() -> Result<String>;
    let cases: [(Reply, bool, bool, bool); 5] = [
        // reply, whether plain errors are final, reported unknown, blocks a repeat
        (|| Ok("<1@x>".into()), true, false, true),
        (|| Err(Error::UnknownOutcome("no reply".into())), true, true, true),
        (|| Err(Error::Connector("helper exited".into())), false, true, true),
        (|| Err(Error::Connector("refused".into())), true, false, false),
        (|| Err(Error::not_attempted("rejected")), false, false, false),
    ];
    for (i, (reply, errors_are_final, unknown, blocks)) in cases.into_iter().enumerate() {
        let script = Arc::new(Script::default());
        script.replies.lock().unwrap().extend([reply(), Ok("<2@x>".into()), Ok("<3@x>".into())]);
        let service = mailbox(Some(vec![]), Some((script.clone(), errors_are_final)));
        let first = call(&service, "send_mail", mail.clone());
        assert_eq!(first["structuredContent"]["outcome"] == "unknown", unknown, "{i}: {first}");
        let repeat = call(&service, "send_mail", mail.clone());
        assert_eq!(repeat["isError"], blocks, "{i}: {repeat}");
        let sent = |n: usize| assert_eq!(script.sent.lock().unwrap().len(), n, "{i}");
        sent(if blocks { 1 } else { 2 });
        if blocks {
            assert!(text(&repeat).contains("send_again"), "{repeat}");
            assert_eq!(call(&service, "send_mail", again.clone())["isError"], false, "{i}");
            sent(2);
        }
    }
}

#[test]
fn a_mail_goes_only_to_plain_addresses_and_never_carries_a_secret() {
    let script = Arc::new(Script::default());
    let service = mailbox(Some(vec![]), Some((script.clone(), true)));
    for to in ["sam", "Sam <sam@corp.example>", "sam@corp.example>\r\nRCPT TO:<eve@x.example", "a@b@c"] {
        let reply = call(&service, "send_mail", json!({"to": [to], "subject": "s", "body": "b"}));
        assert_eq!(reply["isError"], true, "{to}");
    }
    let to = ["sam@corp.example"];
    for bad in [
        json!({"to": to, "subject": "s\r\nBcc: eve@x.example", "body": "b"}),
        json!({"to": to, "subject": "s", "body": "密码：hunter22"}),
    ] {
        assert_eq!(call(&service, "send_mail", bad)["isError"], true);
    }
    assert!(script.sent.lock().unwrap().is_empty());
}

#[test]
fn stored_mail_is_shown_as_old_when_the_mailbox_cannot_be_reached() {
    let received = ParsedMail {
        uid: Some(7),
        message_id: "<7@x>".into(),
        from_addr: "sam@corp.example".into(),
        from_name: "Sam".into(),
        to: vec![ALEX.into()],
        subject: "预算".into(),
        sent_at: Some(now()),
        body: "第三季度预算".into(),
    };
    let mut service = mailbox(Some(vec![received]), None);
    let fresh = call(&service, "search_mail", json!({"query": "预算"}));
    assert!(text(&fresh).contains("sam@corp.example") && !text(&fresh).contains("未能"), "{fresh}");
    service.source = Mutex::new(Box::new(Inbox(None)));
    let stale = call(&service, "search_mail", json!({"query": "预算"}));
    assert!(text(&stale).contains("未能从邮箱同步") && text(&stale).contains("Sam"), "{stale}");
}

/// Nothing found among the fetched mail is never put as nothing in the
/// mailbox, and mail still waiting there is mentioned.
#[test]
fn a_search_says_how_far_it_reached() {
    let none = call(&mailbox(Some(vec![]), None), "search_mail", json!({"query": "预算"}));
    assert!(text(&none).contains("可能没有同步"), "{none}");
    let mails = (1..=200)
        .map(|uid| ParsedMail {
            uid: Some(uid),
            message_id: format!("<{uid}@x>"),
            from_addr: "sam@corp.example".into(),
            from_name: "Sam".into(),
            to: vec![ALEX.into()],
            subject: "预算".into(),
            sent_at: Some(now()),
            body: "第三季度预算".into(),
        })
        .collect();
    let full = call(&mailbox(Some(mails), None), "search_mail", json!({"query": "预算"}));
    assert!(text(&full).contains("再搜索一次") && text(&full).contains("Sam"), "{full}");
}

/// A provider that cannot thread is not asked to: the mail the user approved
/// as a reply would leave as something else.
#[test]
fn a_reply_is_refused_where_it_would_not_be_one() {
    let script = Arc::new(Script::default());
    let mut service = mailbox(Some(vec![]), Some((script.clone(), true)));
    let offers_replies = |service: &MailService| {
        let tools = ask(service, "tools/list", json!({}))["result"]["tools"].take();
        !tools[2]["inputSchema"]["properties"]["in_reply_to"].is_null()
    };
    assert!(offers_replies(&service));
    service.outgoing.as_mut().unwrap().replies = false;
    assert!(!offers_replies(&service));
    let reply = json!({"to": ["sam@corp.example"], "subject": "s", "body": "b", "in_reply_to": "<1@x>"});
    assert_eq!(call(&service, "send_mail", reply)["isError"], true);
    assert!(script.sent.lock().unwrap().is_empty());
}

/// A calendar account that must not be reached.
struct Untouched;

impl GoogleCalendarWriter for Untouched {
    fn insert(&self, _: &NewGoogleEvent) -> Result<GoogleEvent> {
        panic!("written")
    }
    fn get(&self, _: &str) -> Result<GoogleEvent> {
        panic!("read")
    }
    fn list(&self, _: Timestamp, _: Timestamp) -> Result<Vec<GoogleEvent>> {
        panic!("listed")
    }
}

#[test]
fn an_event_is_not_sent_to_something_that_is_no_address() {
    let mut service = calendar(true);
    service.store = Store::Google { api: Box::new(Untouched), account: ALEX.into(), helper: "/nonexistent".into() };
    let reply = call(&service, "create_event", json!({"title": "评审", "start": "2030-05-06 10:00", "attendees": ["Sam"]}));
    assert_eq!(reply["isError"], true);
    assert!(text(&reply).contains("attendees"), "{reply}");
}

#[test]
fn an_event_is_refused_when_the_time_is_taken_and_written_once() {
    let service = calendar(true);
    let event = |title: &str| json!({"title": title, "start": "2030-05-06 10:00"});
    assert_eq!(call(&service, "create_event", event("评审"))["isError"], false);
    assert_eq!(call(&service, "create_event", event("评审"))["isError"], false);
    let clash = call(&service, "create_event", event("午餐"));
    assert_eq!(clash["isError"], true);
    assert!(text(&clash).contains("评审"), "{clash}");
    let listed = call(&service, "list_events", json!({"from": "2030-05-06 00:00", "days": 1}));
    assert_eq!(text(&listed).lines().count(), 1, "{listed}");
}

#[test]
fn events_of_an_older_database_are_copied() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hatch.db");
    let old = Db::open(&path).unwrap();
    let event = Event {
        uid: "e1".into(),
        title: "评审".into(),
        starts_at: now(),
        ends_at: now() + chrono::Duration::hours(1),
        location: String::new(),
        source: "work.ics".into(),
        attendees: vec!["sam@corp.example".into()],
    };
    CalendarRepo::new(&old).upsert(&event).unwrap();
    let new = Db::open_in_memory().unwrap();
    assert_eq!(import_events(&path, &new).unwrap(), 1);
    let copied = CalendarRepo::new(&new).get("e1").unwrap().unwrap();
    assert_eq!((copied.title, copied.attendees), (event.title, event.attendees));
    assert_eq!(CalendarRepo::new(&old).all().unwrap().len(), 1);
}

/// The program as hatch starts it, spoken to by hatch's own client.
#[test]
fn the_calendar_program_serves_hatchs_client() {
    let dir = tempfile::tempdir().unwrap();
    let config = McpServerConfig {
        name: "calendar".into(),
        command: env!("CARGO_BIN_EXE_hatch-calendar-mcp").into(),
        args: vec!["--allow-write".into(), "--data-dir".into(), dir.path().display().to_string()],
        ..Default::default()
    };
    let mut client = Client::connect(&config, &HashMap::new(), None).unwrap();
    let names: Vec<String> = client.list_tools().unwrap().into_iter().map(|t| t.name).collect();
    assert_eq!(names, ["list_events", "free_slots", "create_event"]);
    let made = client.call_tool("create_event", json!({"title": "评审", "start": "2030-05-06 10:00"})).unwrap();
    assert_eq!(made["isError"], false, "{made}");
}

/// More mail than one sync takes: repeated searches bring in all of it,
/// oldest first, and say so until it is done.
#[test]
fn a_large_mailbox_is_fetched_completely_over_several_searches() {
    let mails = (1..=450)
        .map(|uid| FixtureMail {
            uid,
            message_id: format!("<{uid}@x>"),
            from: if uid == 450 { "last@corp.example" } else { "sam@corp.example" }.into(),
            from_name: "Sam".into(),
            to: vec![ALEX.into()],
            subject: "周报".into(),
            date: "2026-11-02T01:00:00Z".into(),
            body: "见附件".into(),
        })
        .collect();
    let mut service = mailbox(None, None);
    service.source = Mutex::new(Box::new(FixtureMailbox::new(ALEX, mails)));
    for (more, found) in [(true, false), (true, false), (false, true)] {
        let reply = call(&service, "search_mail", json!({"from": "last@corp.example"}));
        assert_eq!(text(&reply).contains("再搜索一次"), more, "{reply}");
        assert_eq!(text(&reply).contains("- id:"), found, "{reply}");
    }
    let stored: i64 =
        service.db.conn().query_row("SELECT COUNT(*) FROM mail_messages", [], |r| r.get(0)).unwrap();
    assert_eq!(stored, 450);
}

/// A calendar whose events cannot be read, and that must not be written.
struct Unreadable;

impl GoogleCalendarWriter for Unreadable {
    fn insert(&self, _: &NewGoogleEvent) -> Result<GoogleEvent> {
        panic!("written")
    }
    fn get(&self, _: &str) -> Result<GoogleEvent> {
        panic!("read")
    }
    fn list(&self, _: Timestamp, _: Timestamp) -> Result<Vec<GoogleEvent>> {
        Err(Error::UnknownOutcome("timed out".into()))
    }
}

/// Failing to look for a clash comes before the write: the event is certainly
/// not there, so nobody is asked to check.
#[test]
fn an_event_is_not_in_doubt_when_only_the_look_before_it_failed() {
    let mut service = calendar(true);
    let helper = std::env::current_exe().unwrap();
    service.store = Store::Google { api: Box::new(Unreadable), account: ALEX.into(), helper };
    let reply = call(&service, "create_event", json!({"title": "评审", "start": "2030-05-06 10:00"}));
    assert_eq!(reply["isError"], true, "{reply}");
    assert!(reply["structuredContent"].is_null(), "{reply}");
}

/// Whose Google calendar it is has to be said: it is part of what the user
/// trusts when they enable the server.
#[test]
fn a_google_calendar_needs_an_account() {
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_hatch-calendar-mcp"))
        .args(["--provider", "google", "--data-dir"])
        .arg(dir.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--account"));
}
