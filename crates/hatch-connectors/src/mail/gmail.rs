//! Real Gmail as a mail source / sender, through the `hatch_gws_cli`
//! helper (`gmail +triage` / `+read` / `+send`).
//!
//! The helper owns the credential (the connector's OAuth grant); this
//! module never sees a key, a token or a password — it only passes
//! argv to the helper binary and parses its JSON output. The helper
//! path comes from `HATCH_GWS_CLI` (default `/opt/hatch/bin/hatch_gws_cli`).
//!
//! Scope is always bounded: `+triage --max N` caps the list, and at
//! most that many `+read` calls follow. Gmail has no UIDs, so the
//! sync cursor never advances; re-fetching is harmless (the mail repo
//! stores by stable id, `INSERT OR IGNORE`).
//!
//! `+triage` / `+read` output shapes are parsed tolerantly (several
//! key spellings accepted) because the helper's JSON is only
//! documented by example (`jq '.[].subject'`, `jq '.body_text'`).

use super::gmail_parse::{
    parse_message_list_ids, parse_read_message, parse_send_id, parse_triage_list,
};
use super::{MailSender, MailSource, OutgoingMail, ParsedMail};
use hatch_core::Result;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The helper runner lives in `crate::gws_cli` (shared with Google
/// Calendar); the Gmail names stay as aliases so existing callers
/// and tests do not change.
pub use crate::gws_cli::{CliRunner as GmailCliRunner, ProcessRunner, DEFAULT_GWS_CLI};

/// Hard cap on mails per sync: a pilot run must stay small.
pub const MAX_FETCH: usize = 20;
/// A single helper call may run this long before it is killed.
const TRIAGE_TIMEOUT: Duration = Duration::from_secs(120);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const SEND_TIMEOUT: Duration = Duration::from_secs(120);

/// Gmail source configuration. No credential lives here.
#[derive(Clone, Debug)]
pub struct GmailConfig {
    /// Gmail search query for the triage list (default `is:unread`).
    pub query: Option<String>,
    /// Max mails per sync (default 10, hard-capped at `MAX_FETCH`).
    pub max: usize,
    /// Helper binary path.
    pub cli: PathBuf,
}

impl Default for GmailConfig {
    fn default() -> Self {
        GmailConfig {
            query: None,
            max: 10,
            cli: Self::cli_path(),
        }
    }
}

impl GmailConfig {
    pub fn cli_path() -> PathBuf {
        crate::gws_cli::cli_path()
    }
}

/// The real mailbox: `+triage` for the list, `+read` per message.
pub struct GmailMailbox {
    cfg: GmailConfig,
    runner: Arc<dyn GmailCliRunner>,
}

impl GmailMailbox {
    pub fn new(cfg: GmailConfig) -> Self {
        let cli = cfg.cli.clone();
        GmailMailbox {
            cfg,
            runner: Arc::new(ProcessRunner::new(cli)),
        }
    }

    pub fn with_runner(cfg: GmailConfig, runner: Arc<dyn GmailCliRunner>) -> Self {
        GmailMailbox { cfg, runner }
    }
}

impl MailSource for GmailMailbox {
    fn account(&self) -> String {
        "gmail".to_string()
    }

    fn fetch_new(&mut self, _after_uid: Option<u32>, limit: usize) -> Result<Vec<ParsedMail>> {
        // Gmail has no UIDs: every sync re-lists the most recent N.
        // The repo dedups by stable id, so re-fetching is harmless.
        let n = limit.min(self.cfg.max).min(MAX_FETCH);
        if n == 0 {
            return Ok(vec![]);
        }
        let mut argv: Vec<String> = vec![
            "gmail".into(),
            "+triage".into(),
            "--max".into(),
            n.to_string(),
            "--format".into(),
            "json".into(),
        ];
        if let Some(q) = &self.cfg.query {
            argv.push("--query".into());
            argv.push(q.clone());
        }
        let items = parse_triage_list(&self.runner.run(&argv, TRIAGE_TIMEOUT)?)?;
        let mut mails = Vec::new();
        for item in items.into_iter().take(n) {
            let argv: Vec<String> = vec![
                "gmail".into(),
                "+read".into(),
                "--id".into(),
                item.id.clone(),
                "--headers".into(),
                "--format".into(),
                "json".into(),
            ];
            let out = self.runner.run(&argv, READ_TIMEOUT)?;
            mails.push(parse_read_message(&out, &item.id)?);
        }
        Ok(mails)
    }
}

/// The real sender: `+send`. Only ever constructed for a real-account
/// task, and only ever invoked through the approval-gated
/// `SendEmailExecutor` — an unapproved send never reaches here.
pub struct GmailSender {
    runner: Arc<dyn GmailCliRunner>,
}

impl GmailSender {
    pub fn new(cli: PathBuf) -> Self {
        GmailSender {
            runner: Arc::new(ProcessRunner::new(cli)),
        }
    }

    pub fn with_runner(runner: Arc<dyn GmailCliRunner>) -> Self {
        GmailSender { runner }
    }
}

impl MailSender for GmailSender {
    fn read_sent(&self, message_id: &str) -> Result<ParsedMail> {
        // gmail users.messages.get verifies both the provider id and SENT label.
        let argv = vec!["gmail".into(), "users".into(), "messages".into(), "get".into(),
            "--params".into(), serde_json::json!({"userId":"me", "id":message_id, "format":"raw"}).to_string()];
        let out = self.runner.run(&argv, READ_TIMEOUT)?;
        super::sent_read::parse_gmail_sent(&out, message_id)
    }

    fn send(&self, mail: &OutgoingMail) -> Result<String> {
        let mut argv: Vec<String> = vec![
            "gmail".into(),
            "+send".into(),
            "--to".into(),
            mail.to.join(","),
            "--subject".into(),
            mail.subject.clone(),
            "--body".into(),
            mail.body.clone(),
            "--format".into(),
            "json".into(),
        ];
        if !mail.from.is_empty() {
            argv.push("--from".into());
            argv.push(mail.from.clone());
        }
        let started_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        match self.runner.run(&argv, SEND_TIMEOUT) {
            Ok(out) => Ok(parse_send_id(&out)),
            Err(send_err) => {
                // A failed call does not prove the mail was not sent:
                // the helper can be killed on timeout after Gmail
                // already accepted the message. Reconcile against the
                // sent mailbox before declaring failure — claiming
                // failure here invites a duplicate resend.
                match self.reconcile_sent(mail, started_unix) {
                    Ok(Some(id)) => Ok(id),
                    _ => Err(send_err),
                }
            }
        }
    }
}

impl GmailSender {
    /// Look for this exact message in the sent mailbox: same
    /// recipients, subject and body, sent no earlier than this
    /// attempt (with a small clock-skew allowance). Returns the
    /// provider id when found; the caller's verification gate then
    /// re-reads it independently as usual.
    fn reconcile_sent(&self, mail: &OutgoingMail, started_unix: u64) -> Result<Option<String>> {
        let Some(first_to) = mail.to.first() else {
            return Ok(None);
        };
        let after = started_unix.saturating_sub(120);
        let query = format!("in:sent to:{first_to} after:{after}");
        let argv: Vec<String> = vec![
            "gmail".into(),
            "users".into(),
            "messages".into(),
            "list".into(),
            "--params".into(),
            serde_json::json!({"userId": "me", "q": query, "maxResults": 10}).to_string(),
        ];
        let out = self.runner.run(&argv, READ_TIMEOUT)?;
        for id in parse_message_list_ids(&out) {
            let Ok(sent) = self.read_sent(&id) else {
                continue;
            };
            if sent.subject == mail.subject
                && same_recipients(&sent.to, &mail.to)
                && sent.body.trim() == mail.body.trim()
            {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }
}

/// Bare lowercase address from a `Name <addr>` or plain `addr` entry.
fn normalize_addr(raw: &str) -> String {
    let addr = match (raw.rfind('<'), raw.rfind('>')) {
        (Some(open), Some(close)) if close > open => &raw[open + 1..close],
        _ => raw,
    };
    addr.trim().to_ascii_lowercase()
}

fn same_recipients(a: &[String], b: &[String]) -> bool {
    let mut a: Vec<String> = a.iter().map(|s| normalize_addr(s)).collect();
    let mut b: Vec<String> = b.iter().map(|s| normalize_addr(s)).collect();
    a.sort();
    b.sort();
    a == b
}
#[cfg(test)]
#[path = "../../tests/unit/mail/gmail.rs"]
mod tests;
