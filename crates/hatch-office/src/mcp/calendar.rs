//! `hatch-calendar-mcp`: one calendar as MCP tools.
//!
//! The on-device calendar lives in a database of this server's own; CalDAV
//! sync runs against that database from the command line.

use super::{plain_address, Attempts, Service, ToolDef, SEND_AGAIN_ARG};
use chrono::Duration;
use hatch_connectors::{CalendarRepo, Event, GoogleCalendarWriter, NewGoogleEvent};
use hatch_core::secrets::redact;
use hatch_core::time::{fmt_local, now, parse_rfc3339, Timestamp};
use hatch_core::{ids, Error, Result};
use hatch_store::{rusqlite, Db, DbResultExt};
use hatch_tools::builtin::parse_user_time;
use hatch_tools::tool::{arg_opt_str, arg_str, arg_str_list, arg_u64};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Where the events are.
pub enum Store {
    /// This server's database.
    Local,
    /// The primary Google calendar of `account`, through a helper program.
    Google { api: Box<dyn GoogleCalendarWriter>, account: String, helper: PathBuf },
}

pub struct CalendarService {
    pub db: Db,
    pub tz: chrono_tz::Tz,
    pub store: Store,
    pub allow_write: bool,
}

/// An event as this server shows it.
struct Shown {
    id: String,
    title: String,
    start: Timestamp,
    end: Timestamp,
    location: String,
    attendees: Vec<String>,
}

impl CalendarService {
    fn between(&self, start: &Timestamp, end: &Timestamp) -> Result<Vec<Shown>> {
        Ok(match &self.store {
            Store::Local => CalendarRepo::new(&self.db)
                .between(start, end)?
                .into_iter()
                .map(|e| Shown {
                    id: e.uid,
                    title: e.title,
                    start: e.starts_at,
                    end: e.ends_at,
                    location: e.location,
                    attendees: e.attendees,
                })
                .collect(),
            Store::Google { api, helper, .. } => {
                found(helper)?;
                api.list(*start, *end)?
                    .into_iter()
                    .map(|e| Shown {
                        id: e.id,
                        title: e.title,
                        start: e.start,
                        end: e.end,
                        location: e.location,
                        attendees: e.attendees,
                    })
                    .collect()
            }
        })
    }

    fn line(&self, e: &Shown) -> String {
        let mut line = format!("- {} — {} {}", fmt_local(&e.start, &self.tz), fmt_local(&e.end, &self.tz), e.title);
        if !e.location.is_empty() {
            line.push_str(&format!(" @{}", e.location));
        }
        if !e.attendees.is_empty() {
            line.push_str(&format!("，参加人: {}", e.attendees.join(", ")));
        }
        line.push_str(&format!("（id: {}）", e.id));
        line
    }

    fn list(&self, args: &Value) -> Result<String> {
        let from = match arg_opt_str(args, "from") {
            Some(s) => parse_user_time(s, &self.tz)?,
            None => now(),
        };
        let days = arg_u64(args, "days", 7).clamp(1, 62) as i64;
        let events = self.between(&from, &(from + Duration::days(days)))?;
        if events.is_empty() {
            return Ok(format!("从 {} 起 {days} 天内没有日程。", fmt_local(&from, &self.tz)));
        }
        Ok(redact(&events.iter().map(|e| self.line(e)).collect::<Vec<_>>().join("\n")))
    }

    fn free_slots(&self, args: &Value) -> Result<String> {
        let from = now();
        let until = from + Duration::days(arg_u64(args, "days", 5).clamp(1, 30) as i64);
        let length = Duration::minutes(arg_u64(args, "duration_minutes", 60).clamp(15, 480) as i64);
        let limit = arg_u64(args, "limit", 5).clamp(1, 20) as usize;
        let hours = (9, 18);
        let slots = match &self.store {
            Store::Local => CalendarRepo::new(&self.db).free_slots(&from, &until, length, hours, &self.tz, limit)?,
            Store::Google { .. } => {
                let busy = Db::open_in_memory()?;
                let repo = CalendarRepo::new(&busy);
                for e in self.between(&from, &until)?.into_iter().filter(|e| e.end > e.start) {
                    repo.upsert(&Event {
                        uid: e.id,
                        title: String::new(),
                        starts_at: e.start,
                        ends_at: e.end,
                        location: String::new(),
                        source: String::new(),
                        attendees: vec![],
                    })?;
                }
                repo.free_slots(&from, &until, length, hours, &self.tz, limit)?
            }
        };
        if slots.is_empty() {
            return Ok("工作时间（9:00–18:00）内没有合适的空档。".into());
        }
        Ok(slots
            .iter()
            .map(|(s, e)| format!("- {} — {}", fmt_local(s, &self.tz), fmt_local(e, &self.tz)))
            .collect::<Vec<_>>()
            .join("\n"))
    }

    fn create(&self, args: &Value) -> Result<String> {
        if !self.allow_write {
            return Err(Error::Denied("本服务没有开启日历写入（--allow-write）".into()));
        }
        let title = arg_str(args, "title")?;
        let start = parse_user_time(arg_str(args, "start")?, &self.tz)?;
        let end = match arg_opt_str(args, "end") {
            Some(e) => parse_user_time(e, &self.tz)?,
            None => start + Duration::minutes(arg_u64(args, "duration_minutes", 60).clamp(5, 1440) as i64),
        };
        if end <= start {
            return Err(Error::Invalid("结束时间必须晚于开始时间".into()));
        }
        let location = arg_opt_str(args, "location").unwrap_or_default();
        let mut attendees: Vec<String> =
            arg_str_list(args, "attendees").iter().map(|a| a.trim().to_ascii_lowercase()).collect();
        attendees.sort();
        attendees.dedup();
        if !attendees.is_empty() && matches!(self.store, Store::Local) {
            return Err(Error::Invalid("本机日历不会通知参加人，请去掉 attendees，另行发出邀请".into()));
        }
        // Refused here, where it is certain that nothing was sent.
        if !attendees.iter().all(|a| plain_address(a)) {
            return Err(Error::Invalid("`attendees` 需要完整的邮箱地址".into()));
        }
        let (from, to, guests) = (start.to_rfc3339(), end.to_rfc3339(), attendees.join(","));
        let parts = [title, &from, &to, location, &guests];
        let uid = ids::stable_id("evt", &parts);
        // Nothing is written until the time is known to be free.
        let taken = self.between(&start, &end).map_err(|e| match e {
            Error::NotAttempted { .. } => e,
            other => Error::not_attempted(format!("没有新建：无法确认这个时段是否空闲（{other}）")),
        })?;
        let clash = taken.into_iter().find(|e| {
            // On this device an identical event is this one: writing it again
            // changes nothing.
            !(matches!(self.store, Store::Local) && e.id == uid)
        });
        if let Some(e) = clash {
            return Err(Error::not_attempted(redact(&format!("时段冲突，没有新建。已有日程：\n{}", self.line(&e)))));
        }
        match &self.store {
            Store::Local => {
                CalendarRepo::new(&self.db).upsert(&Event {
                    uid: uid.clone(),
                    title: title.into(),
                    starts_at: start,
                    ends_at: end,
                    location: location.into(),
                    source: "hatch".into(),
                    attendees,
                })?;
                Ok(format!(
                    "已写入本机日历（id: {uid}）。配置了 CalDAV 时，要运行 `hatch-calendar-mcp sync` 才会推送到服务器。"
                ))
            }
            Store::Google { api, account, .. } => {
                let event =
                    NewGoogleEvent { title: title.into(), start, end, location: location.into(), attendees };
                Attempts::new(&self.db).run(
                    &["event", account, title, &from, &to, location, &guests],
                    args.get(SEND_AGAIN_ARG).and_then(Value::as_bool).unwrap_or(false),
                    &now(),
                    |e| matches!(e, Error::NotAttempted { .. } | Error::Invalid(_)),
                    || api.insert(&event).map(|e| format!("已写入 {account} 的 Google 日历（id: {}）", e.id)),
                )
            }
        }
    }
}

/// Copy the events of an older hatch database into `db`. The old file is only
/// read.
pub fn import_events(old: &Path, db: &Db) -> Result<usize> {
    let conn = rusqlite::Connection::open_with_flags(old, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).db()?;
    // Databases from before schema v25 have no attendees.
    let guests = conn.prepare("SELECT attendees_json FROM calendar_events LIMIT 0").is_ok();
    let sql = format!(
        "SELECT uid, title, starts_at, ends_at, location, source, {} FROM calendar_events",
        if guests { "attendees_json" } else { "'[]'" }
    );
    let mut st = conn.prepare(&sql).db()?;
    let rows = st
        .query_map([], |r| {
            let column = |i: usize| r.get::<_, String>(i);
            Ok([column(0)?, column(1)?, column(2)?, column(3)?, column(4)?, column(5)?, column(6)?])
        })
        .db()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .db()?;
    let repo = CalendarRepo::new(db);
    for [uid, title, start, end, location, source, guests] in &rows {
        repo.upsert(&Event {
            uid: uid.clone(),
            title: title.clone(),
            starts_at: parse_rfc3339(start)?,
            ends_at: parse_rfc3339(end)?,
            location: location.clone(),
            source: source.clone(),
            attendees: serde_json::from_str(guests).unwrap_or_default(),
        })?;
    }
    Ok(rows.len())
}

fn found(helper: &Path) -> Result<()> {
    if helper.is_file() {
        return Ok(());
    }
    Err(Error::not_attempted(format!("找不到日历程序 {}", helper.display())))
}

impl Service for CalendarService {
    fn name(&self) -> &'static str {
        "hatch-calendar-mcp"
    }

    fn tools(&self) -> Vec<ToolDef> {
        let which = match &self.store {
            Store::Local => "the on-device calendar".to_string(),
            Store::Google { account, .. } => format!("the primary Google calendar of {account}"),
        };
        let mut tools = vec![
            ToolDef {
                name: "list_events",
                description: format!("List events of {which}."),
                input_schema: json!({"type": "object", "additionalProperties": false, "properties": {
                    "from": {"type": "string", "description": "RFC3339 or 'YYYY-MM-DD HH:MM', default: now"},
                    "days": {"type": "integer", "minimum": 1, "maximum": 62, "description": "Default 7"}
                }}),
            },
            ToolDef {
                name: "free_slots",
                description: format!("Find free slots in {which} within working hours (9:00-18:00)."),
                input_schema: json!({"type": "object", "additionalProperties": false, "properties": {
                    "days": {"type": "integer", "minimum": 1, "maximum": 30, "description": "Days ahead, default 5"},
                    "duration_minutes": {"type": "integer", "minimum": 15, "maximum": 480, "description": "Default 60"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 20}
                }}),
            },
        ];
        if self.allow_write {
            let mut properties = json!({
                "title": {"type": "string"},
                "start": {"type": "string", "description": "RFC3339 or 'YYYY-MM-DD HH:MM'"},
                "end": {"type": "string", "description": "Same formats; default: start plus duration_minutes"},
                "duration_minutes": {"type": "integer", "minimum": 5, "maximum": 1440, "description": "Default 60"},
                "location": {"type": "string"}
            });
            let mut notice = "Nobody is notified.";
            if matches!(self.store, Store::Google { .. }) {
                notice = "Attendees are notified by mail.";
                properties["attendees"] = json!({"type": "array", "items": {"type": "string"}, "description": "Full addresses"});
                properties[SEND_AGAIN_ARG] = json!({"type": "boolean", "description": "Only after an identical event was refused as already created or uncertain, and the user wants it again"});
            }
            tools.push(ToolDef {
                name: "create_event",
                description: format!("Create an event in {which}. Refused when the time is taken. {notice}"),
                input_schema: json!({"type": "object", "additionalProperties": false, "required": ["title", "start"], "properties": properties}),
            });
        }
        tools
    }

    fn call(&self, tool: &str, args: &Value) -> Result<String> {
        match tool {
            "list_events" => self.list(args),
            "free_slots" => self.free_slots(args),
            "create_event" => self.create(args),
            other => Err(Error::Invalid(format!("unknown tool `{other}`"))),
        }
    }
}
