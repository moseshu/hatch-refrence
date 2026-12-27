use super::*;

#[test]
fn store_is_idempotent_and_cursor_monotonic() {
    let db = Db::open_in_memory().unwrap();
    let r = MailRepo::new(&db);
    let now = hatch_core::time::now();
    let m = ParsedMail {
        uid: Some(3),
        message_id: "<a@b>".into(),
        from_addr: "x@y.com".into(),
        from_name: "X".into(),
        to: vec!["me@126.com".into()],
        subject: "季度预算".into(),
        sent_at: Some(now),
        body: "请审批".into(),
    };
    let (id, new) = r.store("me", &m, &now).unwrap();
    assert!(new);
    assert!(!r.store("me", &m, &now).unwrap().1);
    assert_eq!(r.get(&id).unwrap().subject, "季度预算");
    assert_eq!(r.search("me", "预算", 5).unwrap().len(), 1);
    assert_eq!(r.recent("me", 5).unwrap().len(), 1);
    assert_eq!(r.cursor("me").unwrap(), None);
    r.set_cursor("me", 9).unwrap();
    r.set_cursor("me", 4).unwrap();
    assert_eq!(r.cursor("me").unwrap(), Some(9));
}

/// Two accounts in one store: neither finds the other's mail, senders or
/// recipients, and the same message sent to both is kept once for each.
#[test]
fn an_account_reads_only_its_own_mail() {
    let db = Db::open_in_memory().unwrap();
    let r = MailRepo::new(&db);
    let now = hatch_core::time::now();
    let mail = |id: &str, from: &str, to: &str| ParsedMail {
        uid: None,
        message_id: id.into(),
        from_addr: from.into(),
        from_name: from.into(),
        to: vec![to.into()],
        subject: "季度预算".into(),
        sent_at: Some(now),
        body: "请审批".into(),
    };
    let (alex, sam) = ("alex@corp.example", "sam@corp.example");
    r.store(alex, &mail("<1@x>", "li@corp.example", alex), &now).unwrap();
    r.store(sam, &mail("<2@x>", "wang@corp.example", sam), &now).unwrap();
    for account in [alex, sam] {
        assert!(r.store(account, &mail("<3@x>", "all@corp.example", "team@corp.example"), &now).unwrap().1);
    }
    // One mailbox, whatever the case its address is written in.
    assert!(!r.store("Alex@Corp.example", &mail("<1@x>", "li@corp.example", alex), &now).unwrap().1);
    for (account, own, other) in [(alex, "li@corp.example", "wang@"), (sam, "wang@corp.example", "li@")] {
        let upper = account.to_uppercase();
        let found = [
            r.recent(&upper, 10).unwrap(),
            r.search(&upper, "预算", 10).unwrap(),
            r.search_keywords(&upper, "预算", None, 10).unwrap().mails,
        ];
        for mails in found {
            assert_eq!(mails.len(), 2, "{account}");
            assert!(mails.iter().any(|m| m.from_addr == own), "{account}");
            assert!(!mails.iter().any(|m| m.from_addr.starts_with(other)), "{account}");
        }
        let people = r.participants(&upper).unwrap();
        assert!(people.iter().any(|(a, _)| a == own) && !people.iter().any(|(a, _)| a.starts_with(other)), "{people:?}");
    }
    assert!(r.recent("robin@corp.example", 10).unwrap().is_empty());
}
