use super::*;

fn fm(uid: u32) -> FixtureMail {
    FixtureMail {
        uid,
        message_id: format!("<{uid}@x>"),
        from: "A@X.com".into(),
        from_name: "A".into(),
        to: vec!["me@126.com".into()],
        subject: format!("s{uid}"),
        date: "2026-11-02T01:00:00Z".into(),
        body: "b".into(),
    }
}

#[test]
fn mailbox_respects_cursor_and_limit() {
    let mut mb = FixtureMailbox::new("me", vec![fm(3), fm(1), fm(2)]);
    assert_eq!(mb.fetch_new(None, 10).unwrap().len(), 3);
    let got = mb.fetch_new(Some(1), 1).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].uid, Some(3));
    assert_eq!(got[0].from_addr, "a@x.com");
}

#[test]
fn outbox_writes_eml_and_index() {
    let dir = tempfile::tempdir().unwrap();
    let ob = FileOutbox::new(dir.path(), "me@126.com").unwrap();
    let id = ob
        .send(&OutgoingMail {
            from: "ignored".into(),
            to: vec!["b@y.com".into()],
            subject: "Re: hi".into(),
            body: "ok".into(),
            in_reply_to: None,
            references: vec![],
        })
        .unwrap();
    let e = ob.entries().unwrap();
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].message_id, id);
    let eml = std::fs::read_to_string(dir.path().join(&e[0].file)).unwrap();
    assert!(eml.starts_with("From: me@126.com"));
}
