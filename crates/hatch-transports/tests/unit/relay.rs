use super::*;
use crate::transport::{PollReport, TurnRunner};
use std::path::Path;
use std::sync::Mutex;

/// A transport that only records what it was asked to send.
struct RecordingTransport {
    sent: Mutex<Vec<OutboundMessage>>,
}

impl RecordingTransport {
    fn new() -> Self {
        RecordingTransport { sent: Mutex::new(Vec::new()) }
    }
}

impl Transport for RecordingTransport {
    fn name(&self) -> &str {
        "recording"
    }
    fn status(&self) -> crate::transport::TransportStatus {
        crate::transport::TransportStatus {
            name: "recording".into(),
            configured: true,
            detail: "test double".into(),
            guidance: String::new(),
        }
    }
    fn list_chats(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn send(&self, msg: &OutboundMessage) -> Result<String> {
        self.sent.lock().unwrap().push(msg.clone());
        Ok("recorded".into())
    }
    fn poll_once(
        &self,
        _runner: &dyn TurnRunner,
        _deliver: &dyn Fn(&InboundMessage, &TurnOutcome) -> Result<RelayOutcome>,
    ) -> Result<PollReport> {
        Ok(PollReport::default())
    }
}

fn relay(dir: &Path) -> (Arc<RecordingTransport>, Relay) {
    let t = Arc::new(RecordingTransport::new());
    let r = Relay::new(t.clone(), ChatStore::new(dir), dir.join("artifacts"), None);
    (t, r)
}

fn draft(chat: &str) -> Draft {
    Draft {
        chat_id: chat.into(),
        text: "草稿内容".into(),
        labels: vec![],
        widget: None,
        artifact_id: None,
        prepared_by: "sa_worker1".into(),
        facts: vec!["事实一".into()],
        needs_capability: None,
    }
}

#[test]
fn draft_without_main_decision_does_not_send() {
    let dir = tempfile::tempdir().unwrap();
    let (t, r) = relay(dir.path());
    let d = draft("family");
    let id = r.submit_draft(&d).unwrap();
    assert_eq!(t.sent.lock().unwrap().len(), 0, "submitting a draft must not send");
    assert_eq!(r.pending_drafts("family").unwrap().len(), 1);
    assert_eq!(r.pending_drafts("family").unwrap()[0].0, id);
    // A refused decision also sends nothing.
    let out = r.deliver_draft(&d, &MainDecision::refuse("不合适")).unwrap();
    assert!(matches!(out, RelayOutcome::Blocked { .. }));
    assert!(t.sent.lock().unwrap().is_empty());
}

#[test]
fn draft_with_main_decision_sends_and_the_main_agent_may_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let (t, r) = relay(dir.path());
    let d = draft("family");
    let out = r.deliver_draft(&d, &MainDecision::approve_as("主 agent 转述：草稿内容", "已核对")).unwrap();
    let RelayOutcome::Sent { message, redacted } = out else {
        panic!("expected sent, got {out:?}")
    };
    assert!(!redacted);
    assert_eq!(message.text, "主 agent 转述：草稿内容");
    assert_eq!(t.sent.lock().unwrap().len(), 1);
    // The worker's facts are never sent.
    assert!(!t.sent.lock().unwrap()[0].text.contains("事实一"));
}

#[test]
fn draft_is_discretion_checked_on_the_final_text() {
    let dir = tempfile::tempdir().unwrap();
    let (t, r) = relay(dir.path());
    let store = ChatStore::new(dir.path());
    store.write_discretion("family", "forbid: mail\n").unwrap();
    let d = Draft { labels: vec![ContentKind::Mail], ..draft("family") };
    let out = r.deliver_draft(&d, &MainDecision::approve("好")).unwrap();
    assert!(matches!(out, RelayOutcome::Blocked { .. }), "{out:?}");
    assert!(t.sent.lock().unwrap().is_empty(), "blocked draft must not send");
    // Rewriting the draft to clean text lets the same decision relay it.
    let out = r
        .deliver_draft(&d, &MainDecision::approve_as("只是问候", "已改写，去掉邮件内容"))
        .unwrap();
    assert!(matches!(out, RelayOutcome::Sent { .. }), "{out:?}");
    assert_eq!(t.sent.lock().unwrap().len(), 1);
}

#[test]
fn main_turn_answer_is_checked_too() {
    let dir = tempfile::tempdir().unwrap();
    let (t, r) = relay(dir.path());
    let store = ChatStore::new(dir.path());
    store.write_discretion("family", "forbid: mail\n").unwrap();
    let msg = InboundMessage {
        channel: "pipe".into(),
        chat: "family".into(),
        sender: "alice".into(),
        text: "hi".into(),
        image: None,
    };
    let outcome = TurnOutcome { text: "邮件说……".into(), labels: vec![ContentKind::Mail], ..Default::default() };
    let out = r.deliver_main(&msg, &outcome).unwrap();
    assert!(matches!(out, RelayOutcome::Blocked { .. }));
    assert!(t.sent.lock().unwrap().is_empty());
}
