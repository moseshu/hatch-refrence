use super::*;

#[test]
fn unread_outputs_are_surfaced_newest_first_within_budget() {
    let db = Db::open_in_memory().unwrap();
    let w = WorkerOutputs::new(&db);
    let now = hatch_core::time::now();
    w.add("brief", "每日简报 2026-11-02", "旧内容", &now).unwrap();
    w.add("brief", "每日简报 2026-11-03", &"很长的内容".repeat(400), &now).unwrap();
    let unread = w.unread().unwrap();
    let (lines, ids) = handoff_lines(&unread, &chrono_tz::Asia::Shanghai, 300);
    assert_eq!(ids.len(), 2);
    assert!(lines[0].contains("11-03") && lines[0].contains("未放入上下文"));
    assert!(lines[1].contains("旧内容"));
    w.mark_read(&ids, &now).unwrap();
    assert!(w.unread().unwrap().is_empty());
}
