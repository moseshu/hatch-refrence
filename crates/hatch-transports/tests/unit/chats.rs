use super::*;

#[test]
fn discretion_round_trips_and_missing_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChatStore::new(dir.path());
    assert!(store.read_discretion("family").unwrap().forbidden.is_empty());
    let rules = store.write_discretion("family", "forbid: mail\nforbid: files\n").unwrap();
    assert_eq!(rules.forbidden.len(), 2);
    assert_eq!(store.read_discretion("family").unwrap(), rules);
    assert!(store.write_discretion("family", "forbid: nope\n").is_err());
    // The bad write left the previous file untouched.
    assert_eq!(store.read_discretion("family").unwrap(), rules);
    assert!(store.discretion_path("../evil").is_err());
    assert_eq!(store.list_chats().unwrap(), vec!["family"]);
}

#[test]
fn resolve_session_is_stable_and_repairs_a_dead_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChatStore::new(dir.path());
    let db = Db::open_in_memory().unwrap();
    let a = store.resolve_session(&db, "family", "pipe").unwrap();
    let b = store.resolve_session(&db, "family", "pipe").unwrap();
    assert_eq!(a, b, "same chat resolves to the same session");
    let other = store.resolve_session(&db, "work", "pipe").unwrap();
    assert_ne!(a, other, "different chats get different sessions");
    // Corrupt the mapping: a fresh session is created, not a crash.
    std::fs::write(store.chat_dir("family").unwrap().join("session.json"), "{\"session_id\": \"ses_gone\"}").unwrap();
    let c = store.resolve_session(&db, "family", "pipe").unwrap();
    assert_ne!(c, a);
    assert!(SessionStore::new(&db).exists(&c).unwrap());
}

#[test]
fn per_chat_sessions_are_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChatStore::new(dir.path());
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let a = store.resolve_session(&db, "chat-a", "pipe").unwrap();
    let b = store.resolve_session(&db, "chat-b", "pipe").unwrap();
    let sessions = SessionStore::new(&db);
    sessions.append(&a, &hatch_llm::ChatMessage::user("A 的秘密计划"), hatch_core::Trust::User, &now).unwrap();
    let (_, a_msgs) = sessions.active(&a).unwrap();
    let (_, b_msgs) = sessions.active(&b).unwrap();
    assert_eq!(a_msgs.len(), 1);
    assert!(b_msgs.is_empty(), "chat B must never see chat A's messages");
    assert!(!b_msgs.iter().any(|m| m.message.text_content().contains("秘密计划")));
}

#[test]
fn main_and_side_chats_share_memory_but_not_transcripts() {
    // Muse §9.4: the main chat and side chats share memory and
    // goals, but each has its own transcript. Memory lives in the
    // same database for every session; transcripts are per session.
    let dir = tempfile::tempdir().unwrap();
    let store = ChatStore::new(dir.path());
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let main = store.resolve_session(&db, "main", "pipe").unwrap();
    let side = store.resolve_session(&db, "family", "pipe").unwrap();
    // A claim recorded from the main chat …
    let mem = hatch_memory::MemoryStore::new(&db);
    mem.add(
        &hatch_memory::NewClaim::stated("preference:tea", "用户喜欢喝绿茶", "test:main").with_tags(&["preference"]),
        &now,
    )
    .unwrap();
    // … is retrievable from the side chat's side (same database),
    // while the transcripts stay separate.
    let found = hatch_memory::MemoryStore::new(&db).search("绿茶", 5, &now).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0.text, "用户喜欢喝绿茶");
    let sessions = SessionStore::new(&db);
    sessions.append(&main, &hatch_llm::ChatMessage::user("主聊天的消息"), hatch_core::Trust::User, &now).unwrap();
    let (_, side_msgs) = sessions.active(&side).unwrap();
    assert!(side_msgs.is_empty(), "the side chat's transcript is its own");
}

#[test]
fn mentioned_rules_are_recorded_as_long_term_rules() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChatStore::new(dir.path());
    let added = store.record_mentioned("family", "以后不要把邮件发到这个群").unwrap();
    assert_eq!(added, vec![crate::message::ContentKind::Mail]);
    assert!(store.read_discretion("family").unwrap().forbids(crate::message::ContentKind::Mail));
    // Saying it again adds nothing.
    assert!(store.record_mentioned("family", "不要把邮件发到这里").unwrap().is_empty());
    assert!(store.record_mentioned("family", "今天天气不错").unwrap().is_empty());
}
