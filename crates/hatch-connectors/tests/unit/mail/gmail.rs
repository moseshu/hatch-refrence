use super::*;
use hatch_core::Error;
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
}

impl GmailCliRunner for CannedRunner {
    fn run(&self, argv: &[String], _timeout: Duration) -> Result<String> {
        let joined = argv.join(" ");
        if joined.contains("users getProfile") {
            let mut logins = self.logins.lock().unwrap();
            let who = if logins.len() > 1 { logins.remove(0) } else { logins[0].clone() };
            return Ok(serde_json::json!({"emailAddress": who}).to_string());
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

fn triage_json() -> String {
    serde_json::json!([
        {"id": "m1", "from": "李婷 <li.ting@corp.example>", "subject": "明天评审会：方案 B 通过", "date": "2026-11-03T09:00:00+08:00"},
        {"id": "m2", "from": "王宇 <wang.yu@corp.example>", "subject": "预算确认", "date": "2026-11-03T10:00:00+08:00"},
        {"id": "m3", "from": "韩梅梅 <han.mei@partner.example>", "subject": "合作方确认", "date": "2026-11-03T11:00:00+08:00"}
    ])
    .to_string()
}

fn read_json(id: &str) -> String {
    serde_json::json!({
        "id": id,
        "from": "李婷 <li.ting@corp.example>",
        "to": ["moseshu25@gmail.com"],
        "subject": "明天评审会：方案 B 通过",
        "date": "2026-11-03T09:00:00+08:00",
        "body_text": "评审会决定：方案 B 通过。"
    })
    .to_string()
}

#[test]
fn triage_list_parses_and_fetch_is_capped() {
    let items = parse_triage_list(&triage_json()).unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].id, "m1");
    // max=2 caps both the list and the reads.
    let runner = Arc::new(CannedRunner::new(vec![
        ("+triage".into(), triage_json()),
        ("+read".into(), read_json("m1")),
    ]));
    let cfg = GmailConfig {
        query: Some("from:li.ting".into()),
        max: 2,
        cli: PathBuf::from("gws"),
    };
    let mut mb = GmailMailbox::with_runner(cfg, ME, runner.clone());
    let mails = mb.fetch_new(None, 100).unwrap();
    assert_eq!(mails.len(), 2);
    assert_eq!(mails[0].from_addr, "li.ting@corp.example");
    assert_eq!(mails[0].subject, "明天评审会：方案 B 通过");
    assert_eq!(mails[0].body, "评审会决定：方案 B 通过。");
    let calls = runner.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|a| a.contains(&"+read".to_string()))
            .count(),
        2
    );
    assert!(calls[0].contains(&"--max".to_string()));
    assert!(calls[0].contains(&"2".to_string()));
    assert!(calls[0].contains(&"from:li.ting".to_string()));
}

#[test]
fn send_goes_through_the_helper_and_returns_its_id() {
    let runner = Arc::new(CannedRunner::new(vec![(
        "+send".into(),
        serde_json::json!({"id": "18f1a2b3c4d"}).to_string(),
    )]));
    let sender = GmailSender::with_runner(ME, runner.clone());
    let id = sender
        .send(&OutgoingMail {
            from: "moseshu25@gmail.com".into(),
            to: vec!["li.ting@corp.example".into()],
            subject: "邀请：评审会".into(),
            body: "请参加。".into(),
            in_reply_to: None,
            references: vec![],
        })
        .unwrap();
    assert_eq!(id, "18f1a2b3c4d");
    let calls = runner.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains(&"--to".to_string()));
    assert!(calls[0].contains(&"li.ting@corp.example".to_string()));
    assert!(!calls[0].contains(&"+draft".to_string()));
}

fn outgoing() -> OutgoingMail {
    OutgoingMail {
        from: "moseshu25@gmail.com".into(),
        to: vec!["li.ting@corp.example".into()],
        subject: "Invite: review".into(),
        body: "Please attend.".into(),
        in_reply_to: None,
        references: vec![],
    }
}

/// `users messages get` (format raw) response carrying `body`, for a mail
/// sent just after the attempt under test.
fn sent_get_json(id: &str, body: &str) -> String {
    sent_get_json_at(id, body, Some(1))
}

/// The same for a mail dated `minutes` from now, or not dated.
fn sent_get_json_at(id: &str, body: &str, minutes: Option<i64>) -> String {
    use base64::Engine as _;
    let date = minutes
        .map(|m| format!("Date: {}\r\n", (chrono::Utc::now() + chrono::Duration::minutes(m)).to_rfc2822()))
        .unwrap_or_default();
    let rfc822 = format!(
        "From: moseshu25@gmail.com\r\nTo: li.ting@corp.example\r\n{date}Subject: Invite: review\r\n\r\n{body}"
    );
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rfc822.as_bytes());
    serde_json::json!({"id": id, "labelIds": ["SENT"], "raw": raw}).to_string()
}

#[test]
fn send_reconciles_when_helper_fails_but_mail_was_sent() {
    // No canned "+send" response: the helper call errors (as on a
    // timeout kill), but the message is in the sent mailbox.
    let runner = Arc::new(CannedRunner::new(vec![
        (
            "messages list".into(),
            serde_json::json!({"messages": [{"id": "sent1", "threadId": "sent1"}]})
                .to_string(),
        ),
        (
            "messages get".into(),
            sent_get_json("sent1", "Please attend."),
        ),
    ]));
    let sender = GmailSender::with_runner(ME, runner.clone());
    let id = sender.send(&outgoing()).unwrap();
    assert_eq!(id, "sent1");
    let calls = runner.calls.lock().unwrap();
    assert!(calls.iter().any(|a| a.contains(&"list".to_string())));
    assert!(calls.iter().any(|a| a.contains(&"get".to_string())));
}

#[test]
fn send_failure_stays_failure_when_nothing_was_sent() {
    let runner = Arc::new(CannedRunner::new(vec![(
        "messages list".into(),
        serde_json::json!({"resultSizeEstimate": 0}).to_string(),
    )]));
    let sender = GmailSender::with_runner(ME, runner);
    let err = sender.send(&outgoing()).unwrap_err().to_string();
    assert!(err.contains("canned runner"), "{err}");
}

#[test]
fn send_reconcile_rejects_a_different_message() {
    // A sent message to the same person with the same subject but
    // a different body is not this send's receipt.
    let runner = Arc::new(CannedRunner::new(vec![
        (
            "messages list".into(),
            serde_json::json!({"messages": [{"id": "sent1", "threadId": "sent1"}]})
                .to_string(),
        ),
        (
            "messages get".into(),
            sent_get_json("sent1", "Something else entirely."),
        ),
    ]));
    let sender = GmailSender::with_runner(ME, runner);
    assert!(sender.send(&outgoing()).is_err());
}

/// The sent mailbox holding the mail of [`outgoing`], for a send that answers
/// `reply` (`None`: it fails).
fn after_a_send(reply: Option<&str>) -> CannedRunner {
    let mut responses = vec![
        ("messages list".into(), serde_json::json!({"messages": [{"id": "sent1"}]}).to_string()),
        ("messages get".into(), sent_get_json("sent1", "Please attend.")),
    ];
    responses.extend(reply.map(|r| ("+send".to_string(), r.to_string())));
    CannedRunner::new(responses)
}

/// A helper that ends well without naming the mail has given no receipt: the
/// sent mailbox decides, and what it does not show stays unknown.
#[test]
fn a_send_without_an_id_is_looked_up_and_never_assumed() {
    for reply in ["", "ok", "not json at all", "{}", r#"{"id": ""}"#, r#"{"id": " "}"#, r#"{"id": null}"#, "[]"] {
        assert_eq!(parse_send_id(reply), None, "{reply}");
        let sender = GmailSender::with_runner(ME, Arc::new(after_a_send(Some(reply))));
        assert_eq!(sender.send(&outgoing()).unwrap(), "sent1", "{reply}");
        for found in [serde_json::json!({}), serde_json::json!({"messages": [{"id": "unreadable"}]})] {
            let runner = CannedRunner::new(vec![
                ("+send".into(), reply.into()),
                ("messages list".into(), found.to_string()),
            ]);
            let result = GmailSender::with_runner(ME, Arc::new(runner)).send(&outgoing());
            assert!(matches!(result, Err(Error::UnknownOutcome(_))), "{reply}, {found}: {result:?}");
        }
    }
}

/// Another login's sent mailbox proves nothing about this account's mail, even
/// when it holds one just like it. The send may still have gone through, so
/// this is unknown and not "not sent".
#[test]
fn a_send_is_looked_up_only_under_the_login_it_was_sent_with() {
    const OTHER: &str = "sam@corp.example";
    for reply in [None, Some("ok")] {
        // Switched before the look-up, and during it.
        for (logins, searched) in [(vec![ME, OTHER], false), (vec![ME, ME, OTHER], true)] {
            let runner = Arc::new(after_a_send(reply).signed_in(&logins));
            let result = GmailSender::with_runner(ME, runner.clone()).send(&outgoing());
            assert!(matches!(result, Err(Error::UnknownOutcome(_))), "{reply:?}, {logins:?}: {result:?}");
            let calls = runner.calls.lock().unwrap();
            assert_eq!(calls.iter().any(|c| c.contains(&"list".to_string())), searched, "{reply:?}, {logins:?}");
        }
    }
}

/// An identical mail sent a moment ago is not the receipt of this one, which
/// may be meant as a second copy.
#[test]
fn an_earlier_identical_mail_is_not_this_one() {
    for minutes in [Some(-1), None] {
        let runner = CannedRunner::new(vec![
            ("messages list".into(), serde_json::json!({"messages": [{"id": "sent1"}]}).to_string()),
            ("messages get".into(), sent_get_json_at("sent1", "Please attend.", minutes)),
        ]);
        let result = GmailSender::with_runner(ME, Arc::new(runner)).send(&outgoing());
        assert!(matches!(result, Err(Error::UnknownOutcome(_))), "{minutes:?}: {result:?}");
    }
}

#[test]
fn a_mail_is_recognised_whatever_its_line_ends() {
    let runner = CannedRunner::new(vec![
        ("messages list".into(), serde_json::json!({"messages": [{"id": "sent1"}]}).to_string()),
        ("messages get".into(), sent_get_json("sent1", "Please attend.\r\n\r\nThanks.\r\n")),
    ]);
    let mail = OutgoingMail { body: "Please attend.\n\nThanks.".into(), ..outgoing() };
    assert_eq!(GmailSender::with_runner(ME, Arc::new(runner)).send(&mail).unwrap(), "sent1");
}

/// The mail of another login is never handed over as this account's: neither
/// when it was signed in from the start, nor when it was switched on the way.
#[test]
fn mail_is_read_only_under_the_configured_login() {
    for (logins, read) in [(vec!["sam@corp.example"], false), (vec![ME, "sam@corp.example"], true)] {
        let responses = vec![("+triage".into(), triage_json()), ("+read".into(), read_json("m1"))];
        let runner = Arc::new(CannedRunner::new(responses).signed_in(&logins));
        let cfg = GmailConfig { query: None, max: 2, cli: PathBuf::from("gws") };
        let result = GmailMailbox::with_runner(cfg, ME, runner.clone()).fetch_new(None, 10);
        assert!(matches!(result, Err(Error::NotAttempted { .. })), "{logins:?}: {result:?}");
        assert_eq!(!runner.calls.lock().unwrap().is_empty(), read, "{logins:?}");
    }
}

#[test]
fn nothing_is_sent_under_another_login() {
    let responses = vec![("+send".into(), serde_json::json!({"id": "x"}).to_string())];
    let runner = Arc::new(CannedRunner::new(responses).signed_in(&["sam@corp.example"]));
    let sender = GmailSender::with_runner(ME, runner.clone());
    let result = sender.send(&outgoing());
    assert!(matches!(result, Err(Error::NotAttempted { .. })), "{result:?}");
    assert!(runner.calls.lock().unwrap().is_empty());
}
