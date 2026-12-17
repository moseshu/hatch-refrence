use super::*;

#[test]
fn lifecycle_and_events() {
    let db = Db::open_in_memory().unwrap();
    let s = RunStore::new(&db);
    let t = now();
    s.create("sa_1", "session:s", "s", 1, "explore", "数一数文件，密码：hunter22x", RunStatus::Spawned, &t).unwrap();
    s.start("sa_1", "ses_child").unwrap();
    s.event("sa_1", "tool_call", "fs_list path=.").unwrap();
    s.event("sa_1", "tool_result", "ok").unwrap();
    s.finish("sa_1", RunStatus::Completed, &RunResult { steps: 2, answer: "3 个文件".into(), model_calls: 2, ..Default::default() }).unwrap();
    let r = s.get("sa_1").unwrap().unwrap();
    assert_eq!(r.status, RunStatus::Completed);
    assert_eq!(r.child_session, "ses_child");
    assert!(!r.task.contains("hunter22x"));
    assert_eq!(s.events("sa_1").unwrap().iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(s.list(Some("s"), 10).unwrap().len(), 1);
    assert_eq!(s.list(Some("other"), 10).unwrap().len(), 0);
    assert!(RunStatus::Cancelled.is_terminal() && !RunStatus::Running.is_terminal());
    assert!(!RunStatus::Paused.is_terminal());
    assert_eq!(RunStatus::parse("paused"), RunStatus::Paused);
}
