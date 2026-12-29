//! The payloads of mail and calendar proposals and the executors that carry
//! them out in a made-up world. A real account is reached only through the
//! MCP servers of this crate.

use chrono::{DateTime, Utc};
use hatch_connectors::{CalendarRepo, Event, MailSender, OutgoingMail};
use hatch_core::time::fmt_local;
use hatch_core::{Error, Result};
use hatch_tools::{ActionExecutor, ExecContext, WriteTarget};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

// ------------------------------------------------------------------ email

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EmailPayload {
    pub to: Vec<String>,
    pub subject: String,
    pub body: String,
    #[serde(default)]
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
}

impl EmailPayload {
    pub fn preview(&self) -> String {
        let mut s = format!("收件人: {}\n主题: {}\n", self.to.join(", "), self.subject);
        if let Some(r) = &self.in_reply_to {
            s.push_str(&format!("回复: {r}\n"));
        }
        s.push_str("----------------------------------------\n");
        s.push_str(&self.body);
        s
    }
}

pub struct SendEmailExecutor {
    sender: Arc<dyn MailSender>,
    from: String,
}

impl SendEmailExecutor {
    pub fn new(sender: Arc<dyn MailSender>, from: &str) -> Self {
        SendEmailExecutor {
            sender,
            from: from.to_string(),
        }
    }
}

impl ActionExecutor for SendEmailExecutor {
    fn write_target(&self, payload: &Value) -> WriteTarget {
        WriteTarget::at(&["mail", &self.from], payload.clone())
    }

    fn verify(
        &self,
        payload: &Value,
        receipt: &str,
        ctx: &ExecContext,
    ) -> Result<hatch_tools::verification::EvidenceCheck> {
        crate::readers::mail(self.sender.as_ref(), &self.from, payload, receipt, ctx)
    }

    fn observe(
        &self,
        payload: &Value,
        receipt: &str,
        ctx: &ExecContext,
    ) -> Result<std::collections::BTreeMap<String, Value>> {
        crate::readers::mail_fields(self.sender.as_ref(), payload, receipt, ctx)
    }

    fn kind(&self) -> &'static str {
        "send_email"
    }

    fn permitted(&self, _payload: &Value, _ctx: &ExecContext) -> Result<()> {
        self.sender.ready()
    }

    fn execute(&self, payload: &Value, _ctx: &ExecContext) -> Result<String> {
        let p: EmailPayload = serde_json::from_value(payload.clone())?;
        if p.to.is_empty() {
            return Err(Error::Invalid("email has no recipients".into()));
        }
        if hatch_core::secrets::contains_secret(&format!("{} {}", p.subject, p.body)) {
            return Err(Error::SecretRejected(
                "email body contains secret material".into(),
            ));
        }
        let id = self.sender.send(&OutgoingMail {
            from: self.from.clone(),
            to: p.to.clone(),
            subject: p.subject,
            body: p.body,
            in_reply_to: p.in_reply_to,
            references: p.references,
        })?;
        Ok(format!("sent {id} to {}", p.to.join(", ")))
    }
}

// --------------------------------------------------------------- calendar

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EventPayload {
    pub uid: String,
    pub title: String,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    #[serde(default)]
    pub location: String,
    /// Google Calendar guests (real addresses, resolved at execution
    /// time from the approved plan — the model only ever saw codes).
    /// Empty for local events and for guest-less Google events.
    #[serde(default)]
    pub attendees: Vec<String>,
    /// Which calendar: "local" (default; old rows have no field) or
    /// "google" (the real Google Calendar, primary).
    #[serde(default)]
    pub calendar: String,
}

impl EventPayload {
    pub fn preview(&self, tz: &chrono_tz::Tz) -> String {
        let location = if self.location.is_empty() {
            "(未指定)"
        } else {
            &self.location
        };
        let mut s = if self.calendar == "google" {
            // The preview must say where the event goes: a Google
            // event notifies its guests, a local one does not.
            let guests = if self.attendees.is_empty() {
                "(无)".to_string()
            } else {
                self.attendees.join(", ")
            };
            format!(
                "新建日程（Google 日历 primary）: {}\n时间: {} — {}\n地点: {}\n嘉宾: {}",
                self.title,
                fmt_local(&self.starts_at, tz),
                fmt_local(&self.ends_at, tz),
                location,
                guests
            )
        } else {
            format!(
                "新建日程: {}\n时间: {} — {}\n地点: {}",
                self.title,
                fmt_local(&self.starts_at, tz),
                fmt_local(&self.ends_at, tz),
                location
            )
        };
        if self.calendar == "google" {
            s.push_str(if self.attendees.is_empty() {
                "\n通知: 无嘉宾，不发送通知"
            } else {
                "\n通知: 将通过邮件通知嘉宾"
            });
        }
        s
    }
}

/// Where an event goes: a calendar, `default` unless the payload names one.
/// The id it was given when it was proposed says nothing about it.
pub(crate) fn event_target(payload: &Value, default: &str) -> WriteTarget {
    let calendar = payload["calendar"].as_str().filter(|c| !c.is_empty()).unwrap_or(default);
    let mut event = payload.clone();
    if let Some(fields) = event.as_object_mut() {
        fields.remove("uid");
    }
    WriteTarget::at(&["calendar", calendar], event)
}

pub struct CreateEventExecutor;

impl ActionExecutor for CreateEventExecutor {
    fn write_target(&self, payload: &Value) -> WriteTarget {
        event_target(payload, "local")
    }

    fn verify(
        &self,
        payload: &Value,
        _receipt: &str,
        ctx: &ExecContext,
    ) -> Result<hatch_tools::verification::EvidenceCheck> {
        crate::readers::local_event(payload, ctx)
    }

    fn observe(
        &self,
        payload: &Value,
        _receipt: &str,
        ctx: &ExecContext,
    ) -> Result<std::collections::BTreeMap<String, Value>> {
        crate::readers::local_event_fields(payload, ctx)
    }

    fn kind(&self) -> &'static str {
        "create_event"
    }

    /// The one calendar this executor writes: the on-device store. Which
    /// event a proposal means is what the caller's explicit reference
    /// says; its title and time are content, and a revision may change
    /// them. Rows from before the field existed were local.
    fn correction_target(&self, payload: &Value) -> Option<Vec<String>> {
        match payload.get("calendar") {
            None => {}
            Some(c) if matches!(c.as_str(), Some("" | "local")) => {}
            Some(_) => return None,
        }
        Some(vec!["create_event".into(), "local".into()])
    }

    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
        let p: EventPayload = serde_json::from_value(payload.clone())?;
        // Re-check the slot at execution time (after approval, right
        // before the effect): the calendar may have changed since the
        // preview. A *different* event overlapping the slot refuses
        // the create instead of double-booking — the user picks
        // another time. The same uid is this event itself (a
        // re-execution of the same approved action), so it never
        // counts as a conflict: the upsert below is idempotent.
        let clash = CalendarRepo::new(ctx.db)
            .conflicts(&p.starts_at, &p.ends_at)?
            .into_iter()
            .find(|e| e.uid != p.uid);
        if let Some(e) = clash {
            return Err(Error::not_attempted(format!(
                "时段冲突：{}–{} 已有日程《{}》，不会重复建日程；请另选时间",
                hatch_core::time::to_rfc3339(&e.starts_at),
                hatch_core::time::to_rfc3339(&e.ends_at),
                e.title
            )));
        }
        CalendarRepo::new(ctx.db).upsert(&Event {
            uid: p.uid.clone(),
            title: p.title.clone(),
            starts_at: p.starts_at,
            ends_at: p.ends_at,
            location: p.location,
            source: "hatch".into(),
            attendees: p.attendees.clone(),
        })?;
        Ok(format!("event {} created ({})", p.uid, p.title))
    }
}
