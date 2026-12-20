//! A user's account of actions whose outcome was unknown.
//!
//! Reconciling an action changes several records at once (its ledger
//! entry, its approval, the plan step it held, its intent record). Every
//! entry point does that inside one transaction that also records the
//! decision here, keyed by its subject (an approval id or an execution
//! id). The record makes reconciliation idempotent: the same decision
//! again finds the one already made and changes nothing; the opposite
//! decision is refused instead of overwriting it. Two users or processes
//! deciding at once serialize on the transaction, so one decision wins.

use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_store::{params, Connection, DbResultExt, OptionalExtension};

/// What reconciling did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reconciled {
    /// The decision was recorded and the records it covers settled.
    Settled,
    /// The same decision had already been made; nothing changed.
    AlreadySettled,
}

/// The decision recorded for `subject`, if any: `Some(applied)`.
pub fn decision(c: &Connection, subject: &str) -> Result<Option<bool>> {
    c.query_row(
        "SELECT applied FROM reconciliations WHERE subject=?1",
        params![subject],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .db()
    .map(|v| v.map(|a| a != 0))
}

/// Record the decision on `subject`, inside the caller's transaction.
/// `AlreadySettled` when the same decision stands; an error when the
/// opposite one does. The caller settles the records only on `Settled`.
pub fn record(
    c: &Connection,
    subject: &str,
    applied: bool,
    note: &str,
    now: &Timestamp,
) -> Result<Reconciled> {
    match decision(c, subject)? {
        Some(prior) if prior == applied => Ok(Reconciled::AlreadySettled),
        Some(prior) => Err(Error::Invalid(format!(
            "{subject} was already reconciled as {}; a conflicting account is refused",
            words(prior)
        ))),
        None => {
            c.execute(
                "INSERT INTO reconciliations(subject,applied,note,decided_at) VALUES(?1,?2,?3,?4)",
                params![
                    subject,
                    applied as i64,
                    hatch_core::secrets::redact(note),
                    to_rfc3339(now)
                ],
            )
            .db()?;
            Ok(Reconciled::Settled)
        }
    }
}

/// The decision in words, for messages and audit entries.
pub fn words(applied: bool) -> &'static str {
    if applied {
        "applied"
    } else {
        "not applied"
    }
}
