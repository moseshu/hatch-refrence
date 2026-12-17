use super::*;
use hatch_core::time::parse_rfc3339;

#[test]
fn routing_rules() {
    let p = AttentionPolicy::default();
    let day = parse_rfc3339("2026-11-03T06:00:00Z").unwrap(); // 14:00 Shanghai
    let night = parse_rfc3339("2026-11-03T15:00:00Z").unwrap(); // 23:00 Shanghai
    assert!(!p.is_quiet(&day));
    assert!(p.is_quiet(&night));
    assert_eq!(p.route(Priority::High, &day, 0), Delivery::Immediate);
    assert_eq!(p.route(Priority::High, &night, 0), Delivery::Digest);
    assert_eq!(p.route(Priority::Urgent, &night, 0), Delivery::Immediate);
    assert_eq!(p.route(Priority::Urgent, &day, 5), Delivery::Digest);
    assert_eq!(p.route(Priority::Normal, &day, 0), Delivery::Digest);
    assert_eq!(p.route(Priority::Low, &day, 0), Delivery::Silent);
}

#[test]
fn budget_is_enforced_and_notifications_idempotent() {
    let db = Db::open_in_memory().unwrap();
    let policy = AttentionPolicy { daily_budget: 2, ..Default::default() };
    let n = Notifier::new(&db, policy);
    let t = parse_rfc3339("2026-11-03T06:00:00Z").unwrap();
    assert_eq!(n.notify(Priority::Urgent, "a", "m1", &t).unwrap(), Delivery::Immediate);
    assert_eq!(n.notify(Priority::Urgent, "b", "m2", &t).unwrap(), Delivery::Immediate);
    assert_eq!(n.notify(Priority::Urgent, "c", "m3", &t).unwrap(), Delivery::Digest);
    assert_eq!(n.notify(Priority::Urgent, "a again", "m1", &t).unwrap(), Delivery::Silent);
    n.notify(Priority::Normal, "验证码 123456", "m4", &t).unwrap();
    let pending = n.pending(false).unwrap();
    assert_eq!(pending.len(), 4);
    assert_eq!(pending[0].delivery, "immediate");
    assert!(pending.iter().all(|p| !p.text.contains("123456")));
    assert_eq!(n.mark_all_delivered().unwrap(), 4);
    assert!(n.pending(true).unwrap().is_empty());
}

#[test]
fn task_notifications_are_linked_filtered_and_deduped() {
    let db = Db::open_in_memory().unwrap();
    let n = Notifier::new(&db, AttentionPolicy::default());
    let t = parse_rfc3339("2026-11-03T06:00:00Z").unwrap(); // 14:00 Shanghai
    // The same approval twice stores one notification.
    assert_eq!(
        n.notify_for_task("tsk_1", "approval", Priority::High, "任务 A 等待审批", "task:tsk_1:approval:apr_1", &t).unwrap(),
        Delivery::Immediate
    );
    assert_eq!(
        n.notify_for_task("tsk_1", "approval", Priority::High, "任务 A 等待审批", "task:tsk_1:approval:apr_1", &t).unwrap(),
        Delivery::Silent
    );
    n.notify_for_task("tsk_1", "completed", Priority::Normal, "任务 A 已完成", "task:tsk_1:completed", &t).unwrap();
    n.notify_for_task("tsk_2", "failed", Priority::High, "任务 B 失败", "task:tsk_2:failed:x", &t).unwrap();
    let mine = n.pending_for_task("tsk_1", true).unwrap();
    assert_eq!(mine.len(), 2);
    assert!(mine.iter().all(|m| m.task_id == "tsk_1"));
    assert_eq!(mine.iter().find(|m| m.kind == "approval").unwrap().text, "任务 A 等待审批");
    // Marking one delivered removes it from the pending list only.
    assert_eq!(n.mark_delivered(&[mine[0].id.clone()]).unwrap(), 1);
    assert_eq!(n.pending_for_task("tsk_1", true).unwrap().len(), 1);
    assert_eq!(n.pending(true).unwrap().len(), 2);
    // A pre-v18 row (no task link) still reads through the new columns.
    db.conn()
        .execute(
            "INSERT INTO notifications(id, ts, delivery, priority, text, ref_id, delivered) VALUES('ntf_old', '2026-11-03T06:00:00Z', 'digest', 'normal', '旧通知', 'old', 0)",
            [],
        )
        .unwrap();
    assert!(n.pending(true).unwrap().iter().any(|m| m.id == "ntf_old" && m.task_id.is_empty() && m.kind.is_empty()));
}
