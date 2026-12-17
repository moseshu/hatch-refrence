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
    assert_eq!(r.search("预算", 5).unwrap().len(), 1);
    assert_eq!(r.recent(5).unwrap().len(), 1);
    assert_eq!(r.cursor("me").unwrap(), None);
    r.set_cursor("me", 9).unwrap();
    r.set_cursor("me", 4).unwrap();
    assert_eq!(r.cursor("me").unwrap(), Some(9));
}
