use super::*;
use crate::seed::{self, SeedMail};
use hatch_core::time::{parse_rfc3339, to_rfc3339};
use hatch_policy::Priority;
use hatch_store::Db;
use hatch_triage::Category;

fn worker() -> WeeklyReportWorker {
    WeeklyReportWorker {
        router: None,
        attention: AttentionPolicy::default(),
        user_name: "Moses".into(),
        mail_configured: true,
    }
}

fn seed_task(db: &Db, id: &str, title: &str, status: &str, finished: Option<&Timestamp>) {
    let now = to_rfc3339(&parse_rfc3339("2026-11-03T13:00:00Z").unwrap());
    let fin = finished.map(to_rfc3339);
    db.conn()
        .execute(
            "INSERT INTO tasks(id, kind, title, owner, status, last_heartbeat, created_at, updated_at, finished_at)
                 VALUES(?1, 'meeting-brief', ?2, 'test', ?3, ?4, ?4, ?4, ?5)",
            params![id, title, status, now, fin],
        )
        .unwrap();
}

#[test]
fn generate_renders_week_facts_and_excludes_out_of_window() {
    let db = Db::open_in_memory().unwrap();
    let now = parse_rfc3339("2026-11-03T13:00:00Z").unwrap(); // Tue, NY: 2026-W45
    let tz: Tz = "America/New_York".parse().unwrap();
    let old = now - Duration::days(10);

    seed::mail(
        &db,
        "moses@126.example",
        &SeedMail {
            message_id: "<w1@corp>",
            from_addr: "wang@corp.example",
            from_name: "王经理",
            subject: "Q4 预算请今天确认",
            category: Category::Urgent,
            priority: Priority::parse("urgent").unwrap(),
            summary: "财务 18:00 前要最终数字",
            needs_reply: true,
            suspicious: false,
        },
        &now,
    )
    .unwrap();
    seed::mail(
        &db,
        "moses@126.example",
        &SeedMail {
            message_id: "<w-old@corp>",
            from_addr: "old@corp.example",
            from_name: "",
            subject: "上上周的旧邮件",
            category: Category::Newsletter,
            priority: Priority::parse("low").unwrap(),
            summary: "旧内容",
            needs_reply: false,
            suspicious: false,
        },
        &old,
    )
    .unwrap();
    seed::event(
        &db,
        "ev-this",
        "架构评审",
        parse_rfc3339("2026-11-04T20:00:00Z").unwrap(),
        60,
        "",
    )
    .unwrap();
    seed::event(
        &db,
        "ev-next",
        "下周计划会",
        parse_rfc3339("2026-11-10T20:00:00Z").unwrap(),
        30,
        "",
    )
    .unwrap();
    seed::event(
        &db,
        "ev-old",
        "上周回顾",
        parse_rfc3339("2026-10-28T20:00:00Z").unwrap(),
        30,
        "",
    )
    .unwrap();
    seed_task(
        &db,
        "tsk_in",
        "已完成任务A",
        "done",
        Some(&(now - Duration::days(1))),
    );
    seed_task(&db, "tsk_old", "十天前完成的任务", "done", Some(&old));
    seed_task(&db, "tsk_open", "还没做完的任务", "running", None);

    let g = worker()
        .generate(&db, &now, &tz, &CancelToken::new())
        .unwrap();
    assert_eq!(g.week, "2026-W45");
    assert_eq!(g.week_label, "2026-11-02～11-08");
    assert_eq!(g.mail_count, 1);
    assert_eq!(g.event_count, 2);
    assert_eq!(g.tasks_done, 1);
    assert!(g.content.contains("Q4 预算请今天确认"), "{}", g.content);
    assert!(g.content.contains("架构评审"), "{}", g.content);
    assert!(g.content.contains("下周计划会"), "{}", g.content);
    assert!(g.content.contains("已完成任务A"), "{}", g.content);
    assert!(!g.content.contains("上上周的旧邮件"), "{}", g.content);
    assert!(!g.content.contains("上周回顾"), "{}", g.content);
    assert!(!g.content.contains("十天前完成的任务"), "{}", g.content);
    assert!(!g.content.contains("还没做完的任务"), "{}", g.content);
    // No router configured: the report is complete without a
    // summary, and no usage was recorded.
    assert!(!g.content.contains("## 摘要"), "{}", g.content);
    let calls: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM usage_log", [], |r| r.get(0))
        .unwrap();
    assert_eq!(calls, 0);
}

#[test]
fn week_id_follows_the_local_timezone_not_utc() {
    let tz: Tz = "America/New_York".parse().unwrap();
    // 2026-11-02T00:30Z is still Sunday evening in New York.
    let sunday = parse_rfc3339("2026-11-02T00:30:00Z").unwrap();
    assert_eq!(week_id(&sunday, &tz), "2026-W44");
    // 2026-11-02T05:30Z is Monday 00:30 in New York.
    let monday = parse_rfc3339("2026-11-02T05:30:00Z").unwrap();
    assert_eq!(week_id(&monday, &tz), "2026-W45");
}
