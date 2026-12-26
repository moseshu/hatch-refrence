//! The Gmail half of the persisted execution parameters (P0
//! product closed loop): the invite shape, its parsing, and the
//! conversion of stored parameters into the Gmail run the worker
//! executes. Split out of `task_run_params` so neither file grows
//! past the 400-line rule; the two modules are one crate, so the
//! `impl RunParams` block here is the same type.

use super::task_run_params::{
    default_gmail_max, default_gmail_query, default_timezone, RunParams,
};
use crate::commands::task_gmail::{GmailInviteArgs, GmailRun};
use hatch_core::{Error, Result};
use serde::{Deserialize, Serialize};

/// The invite's arguments, mirroring the CLI `--invite-*` flags.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteParams {
    pub event_title: String,
    pub event_start: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub attendee_name: String,
    pub attendee_email: String,
    #[serde(default)]
    pub topics: String,
    /// Also create the event in the selected calendar (its own
    /// approval). Absent in old rows → false.
    #[serde(default)]
    pub create_event: bool,
    /// Which calendar the event goes to: `local` (default, the local
    /// store) or `google` (the real Google Calendar, primary).
    /// Absent in old rows → local.
    #[serde(default = "default_calendar")]
    pub calendar: String,
}

/// Validate a calendar target: `local` (the local store) or
/// `google` (the real Google Calendar, primary). Anything else is
/// refused, never silently treated as local. Shared by the API
/// parser and the CLI flags so both spell it the same way.
pub(crate) fn validate_calendar(value: &str) -> Result<String> {
    match value {
        "local" | "google" => Ok(value.to_string()),
        other => Err(Error::Invalid(format!(
            "calendar 须为 local 或 google，实际 {other}"
        ))),
    }
}

fn default_calendar() -> String {
    "local".to_string()
}

impl RunParams {
    /// Take over the account and scope of a Gmail run of this task: the
    /// reverse of [`RunParams::to_gmail_run`]. The title belongs to the
    /// task, not to the run. A prompt given for the run instructs only
    /// the mail brief (for other kinds the stored prompt is the goal),
    /// and it and invite arguments are replaced only by new ones.
    pub(crate) fn follow_gmail_run(&mut self, run: &GmailRun) {
        self.gmail_user = Some(run.user_email.clone());
        self.gmail_name = Some(run.user_name.clone());
        self.timezone = run.timezone.clone();
        self.gmail_query = run.query.clone();
        self.gmail_max = run.max;
        if self.kind == "meeting-brief" && run.prompt.is_some() {
            self.prompt = run.prompt.clone();
        }
        if let Some(i) = &run.invite {
            self.invite = Some(InviteParams {
                event_title: i.event_title.clone(),
                event_start: i.event_start.clone(),
                location: i.location.clone(),
                attendee_name: i.attendee_name.clone(),
                attendee_email: i.attendee_email.clone(),
                topics: i.topics.clone(),
                create_event: i.create_event,
                calendar: i.calendar.clone(),
            });
        }
    }

    /// Build the Gmail run these parameters describe (gmail source).
    /// Defaults mirror `gmail_run_from_flags`: the title was
    /// already defaulted at creation, so this only fills the invite
    /// arguments through.
    pub fn to_gmail_run(&self) -> Result<GmailRun> {
        let user_email = self
            .gmail_user
            .clone()
            .ok_or_else(|| Error::Invalid("source gmail 需要 gmail_user <邮箱>".into()))?;
        let user_name = self
            .gmail_name
            .clone()
            .unwrap_or_else(|| user_email.clone());
        let invite = self.invite.as_ref().map(|i| GmailInviteArgs {
            event_title: i.event_title.clone(),
            event_start: i.event_start.clone(),
            location: i.location.clone(),
            attendee_name: if i.attendee_name.is_empty() {
                i.attendee_email.clone()
            } else {
                i.attendee_name.clone()
            },
            attendee_email: i.attendee_email.clone(),
            topics: i.topics.clone(),
            create_event: i.create_event,
            calendar: i.calendar.clone(),
        });
        Ok(GmailRun {
            user_email,
            user_name,
            timezone: self.timezone.clone(),
            query: self.gmail_query.clone(),
            max: self.gmail_max,
            title: self.title.clone(),
            prompt: self.prompt.clone(),
            invite,
        })
    }
}

/// The `task run` flags that say what a Gmail run reads, as given.
#[derive(Clone, Debug, Default)]
pub(crate) struct GmailFlags {
    pub user: Option<String>,
    pub name: Option<String>,
    pub timezone: Option<String>,
    pub query: Option<String>,
    pub max: Option<u64>,
    pub prompt: Option<String>,
}

/// [`GmailFlags`] with every omission settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GmailScope {
    pub user: Option<String>,
    pub name: Option<String>,
    pub timezone: String,
    pub query: String,
    pub max: u64,
    pub prompt: Option<String>,
}

impl GmailFlags {
    /// A flag that was not given keeps what the resumed task recorded
    /// for Gmail, and only then takes the default. The recorded name
    /// belongs to the recorded account.
    pub(crate) fn or_recorded(self, stored: Option<&RunParams>) -> GmailScope {
        let old = stored.filter(|p| p.source == "gmail");
        let same_user = old.filter(|p| self.user.is_none() || self.user == p.gmail_user);
        GmailScope {
            name: self.name.or_else(|| same_user.and_then(|p| p.gmail_name.clone())),
            user: self.user.or_else(|| old.and_then(|p| p.gmail_user.clone())),
            timezone: self
                .timezone
                .or_else(|| old.map(|p| p.timezone.clone()))
                .unwrap_or_else(default_timezone),
            query: self
                .query
                .or_else(|| old.map(|p| p.gmail_query.clone()))
                .unwrap_or_else(default_gmail_query),
            max: self
                .max
                .or_else(|| old.map(|p| p.gmail_max))
                .unwrap_or_else(default_gmail_max),
            prompt: self.prompt.or_else(|| old.and_then(|p| p.prompt.clone())),
        }
    }
}

/// Parse the invite object: the three required fields, the rest
/// defaulted — the same requirement as the CLI `--invite-*` flags.
pub(crate) fn parse_invite(v: &serde_json::Value) -> Result<InviteParams> {
    let need = |f: &str| {
        v.get(f)
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .ok_or_else(|| Error::Invalid(format!("invite 缺少字段 {f}（会议邀请需要）")))
    };
    Ok(InviteParams {
        event_title: need("event_title")?,
        event_start: need("event_start")?,
        location: v
            .get("location")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        attendee_name: v
            .get("attendee_name")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        attendee_email: need("attendee_email")?,
        topics: v
            .get("topics")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string(),
        create_event: v
            .get("create_event")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        calendar: validate_calendar(
            v.get("calendar")
                .and_then(|x| x.as_str())
                .unwrap_or("local"),
        )?,
    })
}

/// The title when the client did not give one: kind-based, like the
/// worker's own derivation for a fresh task.
pub(crate) fn default_title(kind: &str, invite: Option<&InviteParams>) -> String {
    match kind {
        "meeting-invite" => format!(
            "邀请：{}",
            invite.map(|i| i.event_title.as_str()).unwrap_or("")
        ),
        "delegate-join" => "汇合：子任务结果".to_string(),
        "weekly-report" => "周报".to_string(),
        _ => "简报：最近邮件".to_string(),
    }
}
