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
    assert_eq!(got[0].uid, Some(2), "what does not fit comes after the cursor");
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

/// An outbox that served two accounts shows each its own.
#[test]
fn an_outbox_lists_what_its_account_sent() {
    let dir = tempfile::tempdir().unwrap();
    for from in ["alex@corp.example", "sam@corp.example"] {
        let mail = OutgoingMail {
            from: from.into(),
            to: vec!["li@corp.example".into()],
            subject: from.into(),
            body: "ok".into(),
            in_reply_to: None,
            references: vec![],
        };
        FileOutbox::new(dir.path(), from).unwrap().send(&mail).unwrap();
    }
    let alex = FileOutbox::new(dir.path(), "Alex@corp.example").unwrap();
    let own: Vec<_> = alex.own_entries().unwrap().into_iter().map(|e| e.subject).collect();
    assert_eq!(own, ["alex@corp.example"]);
    assert_eq!(alex.entries().unwrap().len(), 2);
}
