use super::*;

#[test]
fn state_machine() {
    use SessionState::*;
    assert!(Created.can_go(Navigating) && Navigating.can_go(Ready) && Ready.can_go(Busy) && Busy.can_go(Ready));
    assert!(Navigating.can_go(NeedsUser) && NeedsUser.can_go(Ready));
    assert!(!NeedsUser.can_go(Busy), "a session waiting for the user cannot act");
    assert!(!Closed.can_go(Ready) && Ready.can_go(Closed));
    assert!(!Created.can_go(Ready));
}

#[test]
fn persisted_transitions() {
    let db = Db::open_in_memory().unwrap();
    let s = SessionStore::new(&db);
    let now = hatch_core::time::now();
    let id = s.create("main", "chat:s1", "T1", &now).unwrap();
    s.transition(&id, SessionState::Navigating, "", &now).unwrap();
    s.transition(&id, SessionState::NeedsUser, "需要登录", &now).unwrap();
    assert!(s.transition(&id, SessionState::Busy, "", &now).is_err());
    s.set_page(&id, "http://x/login", "登录", &now).unwrap();
    let r = s.get(&id).unwrap();
    assert_eq!((r.state, r.reason.as_str(), r.url.as_str()), (SessionState::NeedsUser, "需要登录", "http://x/login"));
    assert_eq!(s.close_profile("main", "浏览器已退出", &now).unwrap(), 1);
    assert_eq!(s.get(&id).unwrap().state, SessionState::Closed);
    assert!(s.list(false).unwrap().is_empty());
    assert_eq!(s.list(true).unwrap().len(), 1);
    assert!(s.get("nope").is_err());
}
