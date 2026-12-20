//! Idempotency ledger for external side effects.
//!
//! Before an executor sends a mail it calls [`ActionLedger::begin`] with the
//! action's idempotency key:
//!
//! * `Fresh`       — never attempted (or definitively failed before): go ahead.
//! * `AlreadyDone` — it happened; do not repeat, return the stored result.
//! * `InProgress`  — a previous attempt started but never recorded an outcome
//!   (crash mid-flight). We cannot know whether the mail went out, so we do
//!   **not** resend; the caller must surface this to the user.

use hatch_core::secrets::{self, SecretKind};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::Result;
use hatch_store::{params, Db, DbResultExt, OptionalExtension};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LedgerState {
    Fresh,
    AlreadyDone(String),
    InProgress,
}

/// Ledger status of an action that ran and whose reply reported an error.
pub const REPORTED_ERROR: &str = "reported_error";

pub struct ActionLedger<'a> {
    db: &'a Db,
}

impl<'a> ActionLedger<'a> {
    pub fn new(db: &'a Db) -> Self {
        ActionLedger { db }
    }

    /// Claim the key for one attempt. The read-then-write runs in a
    /// single `BEGIN IMMEDIATE` transaction: two concurrent attempts
    /// for the same key serialize, so exactly one sees `Fresh` and
    /// the other sees `InProgress` (never a duplicate execution, and
    /// never a unique-constraint error surfacing as a failure).
    pub fn begin(&self, key: &str, kind: &str, now: &Timestamp) -> Result<LedgerState> {
        self.db.transaction(|c| {
            let row: Option<(String, String)> = c
                .query_row(
                    "SELECT status, result FROM action_ledger WHERE idempotency_key = ?1",
                    params![key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .db()?;
            match row {
                // It ran: a reported error is no proof nothing changed.
                Some((s, result)) if s == "done" || s == REPORTED_ERROR => {
                    Ok(LedgerState::AlreadyDone(result))
                }
                Some((s, _)) if s == "in_progress" => Ok(LedgerState::InProgress),
                Some(_) => {
                    c.execute(
                        "UPDATE action_ledger SET status = 'in_progress', started_at = ?2, finished_at = NULL WHERE idempotency_key = ?1",
                        params![key, to_rfc3339(now)],
                    )
                    .db()?;
                    Ok(LedgerState::Fresh)
                }
                None => {
                    c.execute(
                        "INSERT INTO action_ledger(idempotency_key, kind, status, result, started_at) VALUES(?1, ?2, 'in_progress', '', ?3)",
                        params![key, kind, to_rfc3339(now)],
                    )
                    .db()?;
                    Ok(LedgerState::Fresh)
                }
            }
        })
    }

    pub fn complete(&self, key: &str, result: &str, now: &Timestamp) -> Result<()> {
        self.finish(key, "done", result, now)
    }

    /// Record that the action ran and its supplier reported an error in
    /// its reply (an MCP `isError` result). It is closed like a completed
    /// action, never reopened for a retry: an error report is no proof
    /// that nothing changed.
    pub fn reported_error(&self, key: &str, result: &str, now: &Timestamp) -> Result<()> {
        self.finish(key, REPORTED_ERROR, result, now)
    }

    /// Record a definite failure (nothing was delivered); a later `begin` may retry.
    pub fn fail(&self, key: &str, error: &str, now: &Timestamp) -> Result<()> {
        self.finish(key, "failed", error, now)
    }

    fn finish(&self, key: &str, status: &str, result: &str, now: &Timestamp) -> Result<()> {
        let conn = self.db.conn();
        let stored_result = if status == "done" {
            let kind: Option<String> = conn
                .query_row(
                    "SELECT kind FROM action_ledger WHERE idempotency_key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()
                .db()?;
            redact_receipt(kind.as_deref().unwrap_or_default(), result)
        } else {
            secrets::redact(result)
        };
        conn.execute(
            "UPDATE action_ledger SET status = ?2, result = ?3, finished_at = ?4 WHERE idempotency_key = ?1",
            params![key, status, stored_result, to_rfc3339(now)],
        )
        .db()?;
        Ok(())
    }

    pub fn status(&self, key: &str) -> Result<Option<String>> {
        self.db
            .conn()
            .query_row("SELECT status FROM action_ledger WHERE idempotency_key = ?1", params![key], |r| r.get(0))
            .optional()
            .db()
    }

    /// Stored outcome of a finished action, if any.
    pub fn result(&self, key: &str) -> Result<Option<String>> {
        self.db
            .conn()
            .query_row("SELECT result FROM action_ledger WHERE idempotency_key = ?1", params![key], |r| r.get(0))
            .optional()
            .db()
    }
}

/// Successful executor receipts carry lookup keys for resuming. Preserve
/// numeric IDs in the executor's reference field while redacting the rest
/// of the receipt. Other secret kinds are still redacted in every field.
fn redact_receipt(kind: &str, receipt: &str) -> String {
    let Some((prefix, reference, suffix)) = receipt_reference(kind, receipt) else {
        return secrets::redact(receipt);
    };
    if secrets::kinds(reference)
        .iter()
        .any(|kind| !matches!(kind, SecretKind::BankCard | SecretKind::NationalId))
    {
        return secrets::redact(receipt);
    }
    format!(
        "{}{reference}{}",
        secrets::redact(prefix),
        secrets::redact(suffix)
    )
}

fn receipt_reference<'a>(kind: &str, receipt: &'a str) -> Option<(&'a str, &'a str, &'a str)> {
    let (prefix_len, reference) = match kind {
        "send_email" => {
            let (id, _) = receipt.strip_prefix("sent ")?.split_once(" to ")?;
            if let Some(inner) = id.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
                let (local, domain) = inner.split_once('@')?;
                if !is_identifier(local, b"._+-") || !is_identifier(domain, b".-") {
                    return None;
                }
            } else if !is_identifier(id, b"_-") {
                return None;
            }
            ("sent ".len(), id)
        }
        "create_event" | "create_google_event" => {
            let (id, _) = receipt.strip_prefix("event ")?.split_once(" created (")?;
            if !is_identifier(id, b"_-") {
                return None;
            }
            ("event ".len(), id)
        }
        "create_job" => {
            let heading = "定时任务已创建：";
            let (before, after) = receipt.strip_prefix(heading)?.rsplit_once('（')?;
            let (id, _) = after.split_once('，')?;
            if !id.strip_prefix("job_").is_some_and(|s| {
                s.len() == 16 && s.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) {
                return None;
            }
            (heading.len() + before.len() + '（'.len_utf8(), id)
        }
        _ => return None,
    };
    let (prefix, rest) = receipt.split_at(prefix_len);
    let (_, suffix) = rest.split_at(reference.len());
    Some((prefix, reference, suffix))
}

fn is_identifier(value: &str, punctuation: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || punctuation.contains(&byte))
}

#[cfg(test)]
#[path = "../tests/unit/ledger.rs"]
mod tests;
