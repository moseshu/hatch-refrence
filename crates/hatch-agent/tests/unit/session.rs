use super::*;

#[test]
fn append_active_compact() {
    let db = Db::open_in_memory().unwrap();
    let s = SessionStore::new(&db);
    let now = hatch_core::time::now();
    let id = s.create("t", &now).unwrap();
    s.append(&id, &ChatMessage::user("a"), Trust::User, &now).unwrap();
    let call = ToolCall { id: "c1".into(), name: "mail_search".into(), arguments: serde_json::json!({}) };
    s.append(&id, &ChatMessage::assistant_tools("", vec![call]), Trust::System, &now).unwrap();
    s.append(&id, &ChatMessage::tool("c1", "mail"), Trust::Untrusted, &now).unwrap();
    let seq = s.append(&id, &ChatMessage::user("b"), Trust::User, &now).unwrap();
    let (sum, msgs) = s.active(&id).unwrap();
    assert!(sum.is_none());
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[1].message.tool_calls[0].id, "c1");
    assert_eq!(msgs[2].trust, Trust::Untrusted);
    s.compact(&id, seq - 1, "earlier: user asked a", &now).unwrap();
    let (sum, msgs) = s.active(&id).unwrap();
    assert_eq!(sum.as_deref(), Some("earlier: user asked a"));
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].message.text_content(), "b");
    assert_eq!(s.latest().unwrap().as_deref(), Some(id.as_str()));
    assert!(s.append("nope", &ChatMessage::user("x"), Trust::User, &now).is_err());
}

#[test]
fn fork_and_rewind_keep_transcripts_well_formed() {
    let db = Db::open_in_memory().unwrap();
    let s = SessionStore::new(&db);
    let now = hatch_core::time::now();
    let id = s.create("t", &now).unwrap();
    s.append(&id, &ChatMessage::user("one"), Trust::User, &now).unwrap(); // 1
    s.append(&id, &ChatMessage::assistant("ok one"), Trust::System, &now).unwrap(); // 2
    s.compact(&id, 2, "summary of one", &now).unwrap(); // 3 = summary
    s.append(&id, &ChatMessage::user("two"), Trust::User, &now).unwrap(); // 4
    let call = ToolCall { id: "c1".into(), name: "fs_read".into(), arguments: serde_json::json!({}) };
    s.append(&id, &ChatMessage::assistant_tools("", vec![call]), Trust::System, &now).unwrap(); // 5
    s.append(&id, &ChatMessage::tool("c1", "data"), Trust::Untrusted, &now).unwrap(); // 6
    s.append(&id, &ChatMessage::assistant("done two"), Trust::System, &now).unwrap(); // 7

    let f = s.fork(&id, &now).unwrap();
    assert_eq!(s.active(&f).unwrap(), s.active(&id).unwrap());
    assert_eq!(s.transcript(&f).unwrap().len(), 7);

    let e = s.rewind(&id, 5).unwrap_err().to_string();
    assert!(e.contains("fs_read") && e.contains("--to 4") && e.contains("--to 6"), "{e}");
    assert_eq!(s.rewind(&id, 6).unwrap(), RewindReport { removed: 1, uncompacted: 0 });
    // Cutting before the summary brings the compacted rows back.
    assert_eq!(s.rewind(&id, 2).unwrap(), RewindReport { removed: 4, uncompacted: 2 });
    let (sum, msgs) = s.active(&id).unwrap();
    assert!(sum.is_none());
    assert_eq!(msgs.iter().map(|m| m.message.text_content()).collect::<Vec<_>>(), vec!["one", "ok one"]);
    assert!(s.rewind(&id, 99).is_err());
    // The fork is untouched.
    assert_eq!(s.transcript(&f).unwrap().len(), 7);
    assert_eq!(s.list(false, 10).unwrap().len(), 2);
    s.create("subagent:sa_x", &now).unwrap();
    assert_eq!(s.list(false, 10).unwrap().len(), 2);
    assert_eq!(s.list(true, 10).unwrap().len(), 3);
}

#[test]
fn delete_removes_session_and_messages() {
    let db = Db::open_in_memory().unwrap();
    let s = SessionStore::new(&db);
    let now = hatch_core::time::now();
    let id = s.create("t", &now).unwrap();
    s.append(&id, &ChatMessage::user("a"), Trust::User, &now).unwrap();
    assert!(s.delete(&id).unwrap());
    assert!(!s.exists(&id).unwrap());
    assert_eq!(s.list(false, 10).unwrap().len(), 0);
    assert!(!s.delete(&id).unwrap(), "second delete reports absent");
}
