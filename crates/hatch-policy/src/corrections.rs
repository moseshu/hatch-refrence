//! T09, T10a: which approvals are attempts at one logical operation.
//!
//! A write proposed as a correction of an earlier approval is, by the
//! proposer's own word, that operation again: with other arguments, or even
//! through another tool. That relation is recorded here when the correction
//! is queued, whatever becomes of either attempt later. So is the relation
//! of an attempt the user found never took effect to the same action
//! proposed again. It is kept apart
//! from the question whether another attempt is allowed: a retry that was
//! allowed (the user found the first one never took effect) still belongs to
//! the operation, so its own unknown outcome holds the next.
//!
//! The rule for the attempts of one operation is asked twice: when a
//! correction is proposed (by dispatch), and again when an approval is about
//! to run, in the transaction that records the attempt
//! ([`ApprovalQueue::overtaken`]), because several corrections can wait for
//! the user side by side.

use crate::approvals::{action_effect, ActionEffect, Approval, ApprovalQueue, ApprovalStatus};
use crate::ledger::{ActionLedger, REPORTED_ERROR};
use crate::revisions::version_on;
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::Result;
use hatch_store::{params, DbResultExt, OptionalExtension};

impl ApprovalQueue<'_> {
    /// The operation `id` belongs to, by the id of its first attempt (in
    /// that attempt's first version). An approval that neither corrects
    /// nor revises another is its own operation.
    fn operation_root(&self, id: &str) -> Result<String> {
        let conn = self.db().conn();
        let first = version_on(&conn, id)?.operation;
        let root: Option<String> = conn
            .query_row(
                "SELECT root_id FROM approval_corrections WHERE approval_id = ?1",
                params![first],
                |r| r.get(0),
            )
            .optional()
            .db()?;
        Ok(root.unwrap_or(first))
    }

    /// Every approval of the operation `id` belongs to, itself included:
    /// the first attempt, its corrections, and all revised versions of
    /// each. Oldest first.
    pub fn operation_attempts(&self, id: &str) -> Result<Vec<Approval>> {
        let root = self.operation_root(id)?;
        let ids: Vec<String> = {
            let conn = self.db().conn();
            let mut st = conn
                .prepare(
                    "WITH linked(id) AS (SELECT ?1 \
                       UNION SELECT approval_id FROM approval_corrections WHERE root_id = ?1) \
                     SELECT id FROM approvals WHERE id IN (SELECT id FROM linked) \
                       OR id IN (SELECT approval_id FROM approval_revisions \
                                 WHERE operation_id IN (SELECT id FROM linked)) \
                     ORDER BY created_at, id",
                )
                .db()?;
            let rows = st.query_map(params![root], |r| r.get(0)).db()?;
            rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>().db()?
        };
        ids.iter().map(|id| self.get(id)).collect()
    }

    /// Record that the approval `id`, just queued, is another attempt at the
    /// operation of `corrects`. Call it in the transaction that queued it.
    pub fn record_correction(&self, id: &str, corrects: &str, now: &Timestamp) -> Result<()> {
        let root = self.operation_root(corrects)?;
        self.db()
            .conn()
            .execute(
                "INSERT OR IGNORE INTO approval_corrections(approval_id, corrects_id, root_id, created_at) \
                 VALUES(?1, ?2, ?3, ?4)",
                params![id, corrects, root, to_rfc3339(now)],
            )
            .db()?;
        Ok(())
    }

    /// Whether nobody knows yet how `a` ended: approved and not finished,
    /// or attempted without an answer. Narrower than an uncertain effect: a
    /// supplier's explicit error is an answer, recorded as such, even
    /// though part of the action may have taken effect.
    pub fn outcome_unknown(&self, a: &Approval) -> Result<bool> {
        Ok(match a.status {
            ApprovalStatus::Approved | ApprovalStatus::NeedsReview => true,
            _ => {
                action_effect(self.db(), a)? == ActionEffect::Uncertain
                    && ActionLedger::new(self.db()).status(&a.idempotency_key)?.as_deref()
                        != Some(REPORTED_ERROR)
            }
        })
    }

    /// Why the approval `id` may no longer run because of another attempt at
    /// its operation, if so: one is running or ended with an unknown
    /// outcome, or one took effect. The user agreed to `id` before that was
    /// known. Approvals that only wait, also approved ones, hold nothing: the
    /// first to be recorded on the ledger goes ahead. Ask in the transaction
    /// that records the attempt.
    pub fn overtaken(&self, id: &str) -> Result<Option<String>> {
        let ledger = ActionLedger::new(self.db());
        for a in self.operation_attempts(id)? {
            if a.id == id {
                continue;
            }
            let entry = ledger.status(&a.idempotency_key)?;
            if a.status == ApprovalStatus::NeedsReview || entry.as_deref() == Some("in_progress") {
                return Ok(Some(format!(
                    "同一操作的审批 {} 结果还未确认（正在执行，或可能已经生效），请先核对",
                    a.id
                )));
            }
            if entry.as_deref() == Some("done") || action_effect(self.db(), &a)? == ActionEffect::Applied {
                return Ok(Some(format!("同一操作已由审批 {} 完成", a.id)));
            }
        }
        Ok(None)
    }
}
