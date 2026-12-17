use super::*;
use hatch_core::Error;
use std::sync::Mutex;

/// Canned runner: answers by substring match on the joined argv,
/// and records every call for assertions.
struct CannedRunner {
    responses: Vec<(String, String)>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl CannedRunner {
    fn new(responses: Vec<(String, String)>) -> Self {
        CannedRunner {
            responses,
            calls: Mutex::new(vec![]),
        }
    }
}

impl GmailCliRunner for CannedRunner {
    fn run(&self, argv: &[String], _timeout: Duration) -> Result<String> {
        self.calls.lock().unwrap().push(argv.to_vec());
        let joined = argv.join(" ");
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
    let mut mb = GmailMailbox::with_runner(cfg, runner.clone());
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
    let sender = GmailSender::with_runner(runner.clone());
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
    assert_eq!(parse_send_id("not json at all"), "not json at all");
    assert_eq!(parse_send_id(""), "gmail-sent");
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

/// `users messages get` (format raw) response carrying `body`.
fn sent_get_json(id: &str, body: &str) -> String {
    use base64::Engine as _;
    let rfc822 = format!(
        "From: moseshu25@gmail.com\r\nTo: li.ting@corp.example\r\nSubject: Invite: review\r\n\r\n{body}"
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
    let sender = GmailSender::with_runner(runner.clone());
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
    let sender = GmailSender::with_runner(runner);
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
    let sender = GmailSender::with_runner(runner);
    assert!(sender.send(&outgoing()).is_err());
}
