//! Real Google Calendar writes through the `hatch_gws_cli` helper
//! (`calendar events insert` / `events get` / `events list`).
//!
//! Same shape as the Gmail module: the helper owns the credential
//! (the connector's OAuth grant); this module never sees a key, a
//! token or a password — it only passes argv to the helper binary
//! and parses its JSON output. The helper path comes from
//! `HATCH_GWS_CLI` (see `crate::gws_cli`).
//!
//! Everything happens on the primary calendar of one configured account,
//! addressed by that account and never as `primary`, which would mean
//! whoever the helper is signed in as. An event with attendees
//! notifies them (`sendUpdates: all`); every insert is followed by
//! an `events get` that reads the event back, and the Google event
//! id is the receipt — never a locally generated id.

use super::google_parse::{parse_event, parse_event_list};
use crate::gws_cli::{read, CliRunner, GoogleAccount, GoogleService, ProcessRunner};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// A single helper call may run this long before it is killed.
const INSERT_TIMEOUT: Duration = Duration::from_secs(120);
const GET_TIMEOUT: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// Most events asked for at a time (Google's own maximum) and most pages one
/// list may take.
const PAGE_SIZE: usize = 2500;
const MAX_PAGES: usize = 10;

/// A new event to create on Google Calendar. Times are UTC; the
/// helper sends them as RFC3339 `dateTime` values.
#[derive(Clone, Debug, PartialEq)]
pub struct NewGoogleEvent {
    pub title: String,
    pub start: Timestamp,
    pub end: Timestamp,
    pub location: String,
    pub attendees: Vec<String>,
}

/// An event as Google returned it. `id` is the receipt: the caller
/// records it, never a locally generated id.
#[derive(Clone, Debug, PartialEq)]
pub struct GoogleEvent {
    pub id: String,
    pub title: String,
    pub start: Timestamp,
    pub end: Timestamp,
    pub location: String,
    pub attendees: Vec<String>,
}

impl GoogleEvent {
    pub fn overlaps(&self, start: &Timestamp, end: &Timestamp) -> bool {
        self.start < *end && self.end > *start
    }
}

/// Where Google Calendar writes go. Returns the event as Google
/// stored it.
pub trait GoogleCalendarWriter: Send + Sync {
    /// Create the event; guests are notified when any are listed.
    fn insert(&self, event: &NewGoogleEvent) -> Result<GoogleEvent>;
    /// Read one event back by its Google id.
    fn get(&self, event_id: &str) -> Result<GoogleEvent>;
    /// All events overlapping `[start, end)` on the primary calendar, or an
    /// error: never a part of them that passes for all.
    fn list(&self, start: Timestamp, end: Timestamp) -> Result<Vec<GoogleEvent>>;
    /// Whose calendar it is; empty when it is nobody's in particular.
    fn account(&self) -> &str {
        ""
    }
}

/// The real writer: `calendar events insert` / `events get` /
/// `events list` through the helper binary.
pub struct GoogleCalendar {
    account: GoogleAccount,
    runner: Arc<dyn CliRunner>,
}

impl GoogleCalendar {
    pub fn new(cli: PathBuf, account: &str) -> Self {
        Self::with_runner(account, Arc::new(ProcessRunner::new(cli)))
    }

    pub fn with_runner(account: &str, runner: Arc<dyn CliRunner>) -> Self {
        GoogleCalendar { account: GoogleAccount::new(account, GoogleService::Calendar, runner.clone()), runner }
    }
}

impl GoogleCalendarWriter for GoogleCalendar {
    fn account(&self) -> &str {
        self.account.address()
    }

    fn insert(&self, event: &NewGoogleEvent) -> Result<GoogleEvent> {
        if event.end <= event.start {
            return Err(Error::Invalid("event ends before it starts".into()));
        }
        let mut body = serde_json::json!({
            "summary": event.title,
            "start": {"dateTime": to_rfc3339(&event.start)},
            "end": {"dateTime": to_rfc3339(&event.end)},
        });
        if !event.location.is_empty() {
            body["location"] = event.location.clone().into();
        }
        if !event.attendees.is_empty() {
            body["attendees"] = event
                .attendees
                .iter()
                .map(|a| serde_json::json!({"email": a}))
                .collect();
        }
        let argv: Vec<String> = vec![
            "calendar".into(),
            "events".into(),
            "insert".into(),
            "--params".into(),
            params_json(self.account.address(), !event.attendees.is_empty()),
            "--json".into(),
            body.to_string(),
        ];
        self.account.verify()?;
        let out = self.runner.run(&argv, INSERT_TIMEOUT)?;
        parse_event(&out)
    }

    fn get(&self, event_id: &str) -> Result<GoogleEvent> {
        let argv: Vec<String> = vec![
            "calendar".into(),
            "events".into(),
            "get".into(),
            "--params".into(),
            serde_json::json!({"calendarId": self.account.address(), "eventId": event_id}).to_string(),
        ];
        self.account.verify()?;
        let out = read(&*self.runner, &argv, GET_TIMEOUT)?;
        parse_event(&out)
    }

    fn list(&self, start: Timestamp, end: Timestamp) -> Result<Vec<GoogleEvent>> {
        self.account.verify()?;
        let mut params = serde_json::json!({
            "calendarId": self.account.address(),
            "timeMin": to_rfc3339(&start),
            "timeMax": to_rfc3339(&end),
            "singleEvents": true,
            "orderBy": "startTime",
            "maxResults": PAGE_SIZE,
        });
        let mut events = Vec::new();
        let mut seen = HashSet::new();
        for _ in 0..MAX_PAGES {
            let argv: Vec<String> = vec![
                "calendar".into(),
                "events".into(),
                "list".into(),
                "--params".into(),
                params.to_string(),
            ];
            let (page, next) = parse_event_list(&read(&*self.runner, &argv, LIST_TIMEOUT)?)?;
            events.extend(page);
            let Some(next) = next else {
                return Ok(events);
            };
            if !seen.insert(next.clone()) {
                break;
            }
            params["pageToken"] = next.into();
        }
        Err(Error::Connector(format!(
            "Google 日历没有返回完整的日程（已读到 {} 个，后面还有），本次查询不完整，请缩小时间范围",
            events.len()
        )))
    }
}

fn params_json(calendar_id: &str, notify: bool) -> String {
    if notify {
        serde_json::json!({"calendarId": calendar_id, "sendUpdates": "all"}).to_string()
    } else {
        serde_json::json!({"calendarId": calendar_id}).to_string()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/calendar/google.rs"]
mod tests;
