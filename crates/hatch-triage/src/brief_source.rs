//! Mail and calendar facts for a brief over a made-up world.

use chrono::{Duration, NaiveTime};
use chrono_tz::Tz;
use hatch_connectors::{CalendarRepo, Event};
use hatch_core::time::{fmt_local, parse_rfc3339, to_rfc3339, Timestamp};
use hatch_core::Result;
use hatch_store::{params, rusqlite, Db, DbResultExt, OptionalExtension};
use hatch_workers::brief::facts::{FactSource, Gathered};

/// How far back mail is considered.
const MAIL_WINDOW_HOURS: i64 = 36;

struct MailRow {
    id: String,
    category: String,
    priority: String,
    summary: String,
    suspicious: bool,
    from: String,
    subject: String,
}

fn mails(db: &Db, since: &Timestamp) -> Result<Vec<MailRow>> {
    let c = db.conn();
    let mut st = c
        .prepare(
            "SELECT t.mail_id, t.category, t.priority, t.summary, t.suspicious, m.from_name, m.from_addr, m.subject
             FROM triage_results t JOIN mail_messages m ON m.id = t.mail_id
             WHERE t.triaged_at >= ?1 AND (t.category IN ('urgent','action','reply') OR t.needs_reply = 1)
             ORDER BY CASE t.priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END, t.triaged_at",
        )
        .db()?;
    let rows = st
        .query_map(params![to_rfc3339(since)], |r| {
            let name: String = r.get(5)?;
            let addr: String = r.get(6)?;
            Ok(MailRow {
                id: r.get(0)?,
                category: r.get(1)?,
                priority: r.get(2)?,
                summary: r.get(3)?,
                suspicious: r.get::<_, i64>(4)? != 0,
                from: if name.is_empty() { addr } else { name },
                subject: r.get(7)?,
            })
        })
        .db()?;
    rows.collect::<rusqlite::Result<Vec<_>>>().db()
}

fn last_triage(db: &Db) -> Result<Option<(String, Option<String>, String)>> {
    db.conn()
        .query_row(
            "SELECT started_at, finished_at, status FROM workflow_runs WHERE workflow = 'mail_triage'
             ORDER BY started_at DESC, rowid DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .db()
}

fn mail_gap(db: &Db, now: &Timestamp, tz: &Tz) -> Result<Option<String>> {
    Ok(match last_triage(db)? {
        None => Some("邮件：还没有运行过分诊，简报不包含邮件".into()),
        Some((started, finished, status)) => {
            let at = parse_rfc3339(finished.as_deref().unwrap_or(&started)).unwrap_or(*now);
            if status != "ok" {
                Some(format!("邮件：最近一次分诊（{}）状态为 {status}，部分邮件可能未处理", fmt_local(&at, tz)))
            } else if *now - at > Duration::hours(24) {
                Some(format!("邮件：最近一次成功分诊在 {}，之后的新邮件没有覆盖", fmt_local(&at, tz)))
            } else {
                None
            }
        }
    })
}

fn event_line(e: &Event, tz: &Tz) -> String {
    let end = e.ends_at.with_timezone(tz).format("%H:%M");
    let place = if e.location.is_empty() { String::new() } else { format!(" @{}", e.location) };
    format!("{}–{} {}{place}", fmt_local(&e.starts_at, tz), end, e.title)
}

/// Today's and tomorrow's mail and events, all of what the database holds.
pub struct OfficeFacts;

impl FactSource for OfficeFacts {
    fn gather(&self, db: &Db, now: &Timestamp, tz: &Tz, g: &mut Gathered) -> Result<()> {
        for m in mails(db, &(*now - Duration::hours(MAIL_WINDOW_HOURS)))? {
            let flag = if m.suspicious { "⚠可疑 " } else { "" };
            let summary = if m.summary.is_empty() { String::new() } else { format!("：{}", m.summary) };
            g.push("mail", "邮件", format!("{flag}[{}|{}] {} —「{}」{summary}", m.category, m.priority, m.from, m.subject), format!("mail:{}", m.id));
        }
        if let Some(gap) = mail_gap(db, now, tz)? {
            g.gaps.push(gap);
        }

        let today = now.with_timezone(tz).date_naive();
        let start = hatch_core::time::local_to_utc(tz, today.and_time(NaiveTime::MIN));
        let end = hatch_core::time::local_to_utc(tz, (today + Duration::days(2)).and_time(NaiveTime::MIN));
        let events = CalendarRepo::new(db).between(&start, &end)?;
        for e in &events {
            g.push("event", "日程", event_line(e, tz), format!("event:{}", e.uid));
        }
        for (i, a) in events.iter().enumerate() {
            for b in &events[i + 1..] {
                if a.overlaps(&b.starts_at, &b.ends_at) {
                    g.push("conflict", "冲突", format!("「{}」与「{}」时间重叠", a.title, b.title), format!("event:{}+{}", a.uid, b.uid));
                }
            }
        }
        let total_events: i64 = db.conn().query_row("SELECT COUNT(*) FROM calendar_events", [], |r| r.get(0)).db()?;
        if total_events == 0 {
            g.gaps.push("日历：还没有导入任何日程，日程部分可能不完整".into());
        }
        Ok(())
    }
}
