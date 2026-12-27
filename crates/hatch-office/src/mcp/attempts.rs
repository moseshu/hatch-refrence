//! What became of each outgoing action.
//!
//! The client can lose a reply that says a mail was sent. The next identical
//! request must then not send it a second time by accident, so every attempt
//! is on record before it starts.

use hatch_core::time::{parse_rfc3339, to_rfc3339, Timestamp};
use hatch_core::{ids, Error, Result};
use hatch_store::{params, Db, DbResultExt, OptionalExtension};
use serde_json::{json, Value};

/// The argument that says an identical action is meant to happen again. It is
/// part of the call the user approves.
pub const SEND_AGAIN_ARG: &str = "send_again";

/// An identical action done longer ago than this is a new one.
const REPEAT_HOURS: i64 = 24;

pub struct Attempts<'a> {
    db: &'a Db,
}

impl<'a> Attempts<'a> {
    pub fn new(db: &'a Db) -> Self {
        Attempts { db }
    }

    /// Run `act` as an attempt at the action `parts` describe. Refused when an
    /// identical one is running, may have happened or happened lately, unless
    /// `again`. `unsent` tells the errors that show nothing was done.
    pub fn run(
        &self,
        parts: &[&str],
        again: bool,
        now: &Timestamp,
        unsent: impl Fn(&Error) -> bool,
        act: impl FnOnce() -> Result<String>,
    ) -> Result<String> {
        let key = ids::stable_id("outgoing", parts);
        self.begin(&key, again, now)?;
        match act() {
            Ok(receipt) => {
                // The action happened; failing to note that must not turn the
                // reply into a failure. The attempt stays "running", which
                // refuses a repeat just the same.
                if let Err(e) = self.note(&key, "done", now) {
                    eprintln!("could not record a finished action: {e}");
                }
                Ok(receipt)
            }
            Err(e) if unsent(&e) => {
                self.note(&key, "failed", now)?;
                Err(e)
            }
            Err(e) => {
                let _ = self.note(&key, "unknown", now);
                Err(match e {
                    Error::UnknownOutcome(_) | Error::PartiallyApplied(_) => e,
                    other => Error::UnknownOutcome(format!("请求已发出，结果未知，请先核对再决定是否重发：{other}")),
                })
            }
        }
    }

    fn begin(&self, key: &str, again: bool, now: &Timestamp) -> Result<()> {
        self.db.transaction(|c| {
            let last: Option<String> = c
                .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0))
                .optional()
                .db()?;
            if let Some(reason) = last.as_deref().and_then(|l| blocks(l, now)).filter(|_| !again) {
                return Err(Error::Denied(format!(
                    "{reason}。本次没有执行。用户核对后仍要再做一次时，带 {SEND_AGAIN_ARG}=true 重新提交"
                )));
            }
            c.execute(
                "INSERT INTO meta(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, record("running", now)],
            )
            .db()?;
            Ok(())
        })
    }

    fn note(&self, key: &str, state: &str, now: &Timestamp) -> Result<()> {
        self.db.set_meta(key, &record(state, now))
    }
}

fn record(state: &str, now: &Timestamp) -> String {
    json!({"state": state, "at": to_rfc3339(now)}).to_string()
}

/// Why the earlier attempt `last` stands in the way of an identical one.
/// A record that cannot be read does.
fn blocks(last: &str, now: &Timestamp) -> Option<String> {
    let last: Value = serde_json::from_str(last).unwrap_or(Value::Null);
    let at = last["at"].as_str().unwrap_or("时间不明");
    match last["state"].as_str() {
        Some("failed") => None,
        Some("done") => {
            let recent = parse_rfc3339(at).map_or(true, |t| *now - t < chrono::Duration::hours(REPEAT_HOURS));
            recent.then(|| format!("内容完全相同的操作已在 {at} 完成"))
        }
        _ => Some(format!("内容完全相同的操作在 {at} 开始，结果未知")),
    }
}
