//! Real Google Calendar writes through the `hatch_gws_cli` helper
//! (`calendar events insert` / `events get` / `events list`).
//!
//! Same shape as the Gmail module: the helper owns the credential
//! (the connector's OAuth grant); this module never sees a key, a
//! token or a password — it only passes argv to the helper binary
//! and parses its JSON output. The helper path comes from
//! `HATCH_GWS_CLI` (see `crate::gws_cli`).
//!
//! Writes go to the `primary` calendar. An event with attendees
//! notifies them (`sendUpdates: all`); every insert is followed by
//! an `events get` that reads the event back, and the Google event
//! id is the receipt — never a locally generated id.

use super::google_parse::{parse_event, parse_event_list};
use crate::gws_cli::{CliRunner, ProcessRunner};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The calendar every write targets (the user's primary calendar).
pub const PRIMARY_CALENDAR_ID: &str = "primary";
/// A single helper call may run this long before it is killed.
const INSERT_TIMEOUT: Duration = Duration::from_secs(120);
const GET_TIMEOUT: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(60);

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
    /// Events overlapping `[start, end)` on the primary calendar.
    fn list(&self, start: Timestamp, end: Timestamp) -> Result<Vec<GoogleEvent>>;
}

/// The real writer: `calendar events insert` / `events get` /
/// `events list` through the helper binary.
pub struct GoogleCalendar {
    runner: Arc<dyn CliRunner>,
}

impl GoogleCalendar {
    pub fn new(cli: PathBuf) -> Self {
        GoogleCalendar {
            runner: Arc::new(ProcessRunner::new(cli)),
        }
    }

    pub fn with_runner(runner: Arc<dyn CliRunner>) -> Self {
        GoogleCalendar { runner }
    }
}

impl GoogleCalendarWriter for GoogleCalendar {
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
            params_json(PRIMARY_CALENDAR_ID, !event.attendees.is_empty()),
            "--json".into(),
            body.to_string(),
        ];
        let out = self.runner.run(&argv, INSERT_TIMEOUT)?;
        parse_event(&out)
    }

    fn get(&self, event_id: &str) -> Result<GoogleEvent> {
        let argv: Vec<String> = vec![
            "calendar".into(),
            "events".into(),
            "get".into(),
            "--params".into(),
            serde_json::json!({"calendarId": PRIMARY_CALENDAR_ID, "eventId": event_id}).to_string(),
        ];
        let out = self.runner.run(&argv, GET_TIMEOUT)?;
        parse_event(&out)
    }

    fn list(&self, start: Timestamp, end: Timestamp) -> Result<Vec<GoogleEvent>> {
        let argv: Vec<String> = vec![
            "calendar".into(),
            "events".into(),
            "list".into(),
            "--params".into(),
            serde_json::json!({
                "calendarId": PRIMARY_CALENDAR_ID,
                "timeMin": to_rfc3339(&start),
                "timeMax": to_rfc3339(&end),
                "singleEvents": true,
                "orderBy": "startTime",
            })
            .to_string(),
        ];
        let out = self.runner.run(&argv, LIST_TIMEOUT)?;
        parse_event_list(&out)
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
