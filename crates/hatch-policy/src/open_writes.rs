//! T09a: the writes nobody knows the end of yet, and which of them a
//! proposal was shown to possibly repeat.
//!
//! A write proposed under another tool, or with other arguments, may repeat
//! one that got no answer although nobody says so. Whether two writes concern
//! the same place is told by their executors (`hatch_tools::write_gate`);
//! this module keeps the records that is decided on: where an attempt went,
//! what is still open in a conversation, what the user was shown about it,
//! and the risk they accepted for one proposal.

use crate::approvals::{Approval, ApprovalQueue, ApprovalStatus};
use crate::ledger::REPORTED_ERROR;
use crate::reconciliation;
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{ids, Error, Result};
use hatch_store::{lineage, params, DbResultExt, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// How the reason of an approval begins that a grant or the autonomy allowed
/// and nobody was asked about.
pub const AUTO_REASON: &str = "自动执行：";

/// How a reason begins that names an earlier write this one may repeat. Such
/// reasons are renewed when what they say no longer holds.
pub const RISK_REASON: &str = "可能重复：";

/// How far an open write is known to have come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenState {
    /// Its attempt began and has not reported back.
    Running,
    /// It was attempted and nobody knows whether it took effect.
    Unknown,
    /// Its supplier answered with an error, which may be a partial one.
    ReportedError,
    /// It had no answer, and the user found that it did take effect.
    Applied,
}

/// Where a write went, as declared by its executor when it was admitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritePlace {
    /// `None` when the executor could not tell.
    pub place: Option<Vec<String>>,
    pub arguments_hash: String,
}

/// An earlier write to look out for.
#[derive(Clone, Debug)]
pub struct OpenWrite {
    pub approval: Approval,
    pub state: OpenState,
    /// Changes whenever its record does.
    pub mark: String,
    /// `None` for one attempted before places were recorded.
    pub went_to: Option<WritePlace>,
}

/// An earlier write a proposal was shown to possibly repeat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownRisk {
    pub about: String,
    pub mark: String,
    pub accepted: bool,
}

impl ApprovalQueue<'_> {
    /// Where the work of `origin` was asked for (see [`lineage::root`]).
    pub fn source_of(&self, origin: &str) -> Result<Option<String>> {
        lineage::root(&self.db().conn(), origin)
    }

    /// The open writes, oldest first, of the conversation `origin` acts for,
    /// whichever plan, task, job or sub-agent of it made them; only those of
    /// `origin` itself when its source cannot be told. A write stays with the
    /// conversation it was admitted for, whatever became known of its origin
    /// since. `except` is left out.
    pub fn open_writes(&self, origin: &str, except: Option<&str>) -> Result<Vec<OpenWrite>> {
        let rows: Vec<(String, String, String, String, Option<String>, String)> = {
            let conn = self.db().conn();
            let mut st = conn
                .prepare(
                    "SELECT a.id, a.origin, a.status, COALESCE(l.status, ''), l.started_at, \
                            COALESCE(l.finished_at, '') || '|' || COALESCE(r.decided_at, '') \
                     FROM approvals a \
                     LEFT JOIN action_ledger l ON l.idempotency_key = a.idempotency_key \
                     LEFT JOIN reconciliations r ON r.subject = a.id \
                     WHERE a.status = 'needs_review' OR l.status IN ('in_progress', ?1) OR r.applied = 1 \
                     ORDER BY a.created_at, a.id",
                )
                .db()?;
            let rows = st
                .query_map(params![REPORTED_ERROR], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
                })
                .db()?;
            rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>().db()?
        };
        let source = self.source_of(origin)?;
        let mut sources: HashMap<String, Option<String>> = HashMap::new();
        let mut acts_for_ours = |of: &str| -> Result<bool> {
            if source.is_none() {
                return Ok(false);
            }
            if let Some(found) = sources.get(of) {
                return Ok(*found == source);
            }
            let found = self.source_of(of)?;
            let ours = found == source;
            sources.insert(of.to_string(), found);
            Ok(ours)
        };
        let mut open = Vec::new();
        for (id, of, status, ledger, started, ended) in rows {
            if except == Some(id.as_str()) {
                continue;
            }
            let admitted_for = lineage::write_source(&self.db().conn(), &id)?;
            let ours = lineage::same_work(&of, origin)
                || (admitted_for.is_some() && admitted_for == source)
                || acts_for_ours(&of)?
                || admitted_for.map_or(Ok(false), |of| acts_for_ours(&of))?;
            if !ours {
                continue;
            }
            let state = if status == "needs_review" {
                OpenState::Unknown
            } else if ledger == "in_progress" {
                OpenState::Running
            } else if ledger == REPORTED_ERROR {
                OpenState::ReportedError
            } else if reconciliation::decision(&self.db().conn(), &id)? == Some(true) {
                OpenState::Applied
            } else {
                continue;
            };
            let mark = ids::digest(&[&status, &ledger, &started.unwrap_or_default(), &ended]);
            open.push(OpenWrite { approval: self.get(&id)?, state, mark, went_to: self.write_place(&id)? });
        }
        Ok(open)
    }

    /// The approvals still waiting for the user as of `now`, oldest first,
    /// of the conversation `origin` acts for, whichever work of it proposed
    /// them; only those of `origin` itself when its source cannot be told.
    pub fn waiting(&self, origin: &str, now: &Timestamp) -> Result<Vec<Approval>> {
        let mut waiting = self.of_conversation(origin, Some(ApprovalStatus::Pending))?;
        waiting.retain(|a| a.status_at(now) == ApprovalStatus::Pending);
        Ok(waiting)
    }

    /// Every approval of the conversation `origin` acts for, or those with
    /// this status, told apart as in [`Self::waiting`]. Oldest first.
    pub fn of_conversation(&self, origin: &str, status: Option<ApprovalStatus>) -> Result<Vec<Approval>> {
        let source = self.source_of(origin)?;
        let mut sources: HashMap<String, bool> = HashMap::new();
        let mut found = Vec::new();
        for a in self.list(status)? {
            let ours = match sources.get(&a.origin) {
                Some(ours) => *ours,
                None => {
                    let ours = lineage::same_work(&a.origin, origin)
                        || (source.is_some() && self.source_of(&a.origin)? == source);
                    sources.insert(a.origin.clone(), ours);
                    ours
                }
            };
            if ours {
                found.push(a);
            }
        }
        found.reverse();
        Ok(found)
    }

    /// Whether approval `id` was proposed after `than`. Their times are kept
    /// to the second, which does not tell two of one turn apart.
    pub fn proposed_after(&self, id: &str, than: &str) -> Result<bool> {
        self.db()
            .conn()
            .query_row(
                "SELECT COALESCE((SELECT rowid FROM approvals WHERE id = ?1) \
                               > (SELECT rowid FROM approvals WHERE id = ?2), 0)",
                params![id, than],
                |r| r.get(0),
            )
            .db()
    }

    /// Where the write `id` went, if that was recorded.
    pub fn write_place(&self, id: &str) -> Result<Option<WritePlace>> {
        let row: Option<(String, String)> = self
            .db()
            .conn()
            .query_row(
                "SELECT place, arguments_hash FROM write_targets WHERE approval_id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .db()?;
        Ok(row.map(|(place, arguments_hash)| WritePlace {
            place: serde_json::from_str(&place).ok(),
            arguments_hash,
        }))
    }

    /// Record where the write `id` goes, and the conversation it is made for.
    /// Call it in the transaction that admits the attempt.
    pub fn record_write_place(&self, id: &str, at: &WritePlace, now: &Timestamp) -> Result<()> {
        let place = match &at.place {
            Some(place) => serde_json::to_string(place)?,
            None => String::new(),
        };
        self.db()
            .conn()
            .execute(
                "INSERT OR REPLACE INTO write_targets(approval_id, place, arguments_hash, created_at) \
                 VALUES(?1, ?2, ?3, ?4)",
                params![id, place, at.arguments_hash, to_rfc3339(now)],
            )
            .db()?;
        let origin = self.get(id)?.origin;
        lineage::record_write(&self.db().conn(), id, &origin)
    }

    /// What the user was shown and agreed to may change only while they are
    /// still to decide: a decision made is on exactly that. Taking it back
    /// ([`Self::reopen`]) comes first.
    fn still_undecided(&self, id: &str) -> Result<()> {
        match self.get(id)?.status {
            ApprovalStatus::Pending => Ok(()),
            status => Err(Error::Conflict(format!("审批 {id} 状态为 {}，确认依据不能再改", status.as_str()))),
        }
    }

    /// Show pending approval `id` with these risks, each `(earlier write,
    /// mark, what to say about it)`, in place of any it was shown with. That
    /// also takes back an acceptance: it was of the old ones. What the
    /// approval does is never touched, only why it waits for the user. An
    /// error for one that is no longer pending.
    pub fn show_risks(&self, id: &str, risks: &[(String, String, String)], now: &Timestamp) -> Result<()> {
        self.db().transaction(|c| {
            self.still_undecided(id)?;
            let mut reasons = self.get(id)?.reasons;
            reasons.retain(|r| !r.starts_with(AUTO_REASON) && !r.starts_with(RISK_REASON));
            reasons.extend(risks.iter().map(|(_, _, say)| format!("{RISK_REASON}{say}")));
            c.execute(
                "UPDATE approvals SET reasons = ?2 WHERE id = ?1 AND status = 'pending'",
                params![id, serde_json::to_string(&reasons)?],
            )
            .db()?;
            c.execute("DELETE FROM approval_risks WHERE approval_id = ?1", params![id]).db()?;
            for (about, mark, _) in risks {
                c.execute(
                    "INSERT OR REPLACE INTO approval_risks(approval_id, about_id, mark, shown_at) VALUES(?1, ?2, ?3, ?4)",
                    params![id, about, mark, to_rfc3339(now)],
                )
                .db()?;
            }
            Ok(())
        })
    }

    /// Bind the decision on pending approval `id` to `basis`: whom the write
    /// is for, where it goes and what it runs with, as the user is shown it
    /// now. An error for one that is no longer pending.
    pub fn bind_basis(&self, id: &str, basis: &str, now: &Timestamp) -> Result<()> {
        self.db().transaction(|c| {
            self.still_undecided(id)?;
            c.execute(
                "INSERT OR REPLACE INTO approval_basis(approval_id, basis, bound_at) VALUES(?1, ?2, ?3)",
                params![id, basis, to_rfc3339(now)],
            )
            .db()?;
            Ok(())
        })
    }

    /// What the decision on approval `id` is bound to; `None` for one that
    /// was proposed where that could not be told, or before it was recorded.
    pub fn basis(&self, id: &str) -> Result<Option<String>> {
        self.db()
            .conn()
            .query_row("SELECT basis FROM approval_basis WHERE approval_id = ?1", params![id], |r| r.get(0))
            .optional()
            .db()
    }

    /// The risks approval `id` was last shown with.
    pub fn shown_risks(&self, id: &str) -> Result<Vec<ShownRisk>> {
        let conn = self.db().conn();
        let mut st = conn
            .prepare("SELECT about_id, mark, accepted_by <> '' FROM approval_risks WHERE approval_id = ?1")
            .db()?;
        let rows = st
            .query_map(params![id], |r| {
                Ok(ShownRisk { about: r.get(0)?, mark: r.get(1)?, accepted: r.get(2)? })
            })
            .db()?;
        rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>().db()
    }

    /// The user, `by`, knows that approval `id` may repeat the writes it was
    /// shown with and wants it done as another one. It counts for this
    /// approval in this state of them only, and settles none of them. Call it
    /// in the transaction that records the decision, before that. An error
    /// for one that is no longer pending.
    pub fn accept_risks(&self, id: &str, by: &str, now: &Timestamp) -> Result<()> {
        self.db().transaction(|c| {
            self.still_undecided(id)?;
            let about: Vec<String> = self.shown_risks(id)?.into_iter().map(|r| r.about).collect();
            if about.is_empty() {
                return Ok(());
            }
            c.execute(
                "UPDATE approval_risks SET accepted_by = ?2, accepted_at = ?3 WHERE approval_id = ?1",
                params![id, by, to_rfc3339(now)],
            )
            .db()?;
            self.db().audit(by, "approval_risk_accepted", &format!("{id} despite {}", about.join(", ")))
        })
    }

    /// Put approved, never attempted `id` before the user again: what they
    /// agreed to is no longer how things stand. `false` when it is no longer
    /// approved.
    pub fn reopen(&self, id: &str, why: &str) -> Result<bool> {
        let changed = self
            .db()
            .conn()
            .execute(
                "UPDATE approvals SET status = 'pending', decided_at = NULL, note = '' \
                 WHERE id = ?1 AND status = 'approved'",
                params![id],
            )
            .db()?;
        if changed > 0 {
            self.db().audit("approvals", "approval_reopened", &format!("{id} — {why}"))?;
        }
        Ok(changed > 0)
    }
}
