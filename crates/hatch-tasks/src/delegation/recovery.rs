//! Durable delegation, part 4: failure rules and cancel.

use super::consume::{load_context, save_context};
use super::types::{ChildSpec, Delegation, DelegationStatus, FailureReport};
use super::DelegationStore;
use crate::events::insert_event;
use crate::task::Lease;
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_store::{params, DbResultExt};

/// How the note about a failed branch starts, whatever the reason.
fn gap_prefix(step: &str) -> String {
    format!("分支 {step} 失败（")
}

/// A step delegated again is open again: the earlier failure is history,
/// and the parent no longer lacks the step for it. Part of the transaction
/// that adds the new child, so nobody reads the failure as still standing.
/// A step the task does itself keeps its failure, whatever its name: another
/// child says nothing about what that step did.
pub(super) fn reopen_step(
    c: &hatch_store::Connection,
    parent_task: &str,
    step_id: &str,
    ts: &str,
) -> Result<()> {
    c.execute(
        "UPDATE task_steps SET status = 'pending', output = '', failure_kind = '', updated_at = ?3 WHERE task_id = ?1 AND step_id = ?2 AND status = 'failed' AND tool = 'delegate.child'",
        params![parent_task, step_id, ts],
    )
    .db()?;
    let replaced = c
        .execute(
            "UPDATE task_delegations SET status = 'superseded', updated_at = ?3 WHERE parent_task = ?1 AND step_id = ?2 AND status = 'failed'",
            params![parent_task, step_id, ts],
        )
        .db()?;
    if replaced > 0 {
        // A parent that stopped to ask what to do about the failure has its
        // answer: it waits for the new child now, however that one ends.
        c.execute(
            "UPDATE tasks SET status = 'queued', blocked_kind = '', error = '', updated_at = ?2 WHERE id = ?1 AND status = 'blocked' AND blocked_kind = 'verification'",
            params![parent_task, ts],
        )
        .db()?;
    }
    let (mut ctx, has_ctx) = load_context(c, parent_task)?;
    let noted = ctx.open_items.len();
    let prefix = gap_prefix(step_id);
    ctx.open_items.retain(|item| !item.starts_with(&prefix));
    if ctx.open_items.len() < noted {
        save_context(c, &ctx, has_ctx, ts)?;
    }
    Ok(())
}

impl<'a> DelegationStore<'a> {
    /// Settle every failed branch by its failure kind. A failure whose
    /// step was delegated again since is only history: the later child
    /// answers for the step, whatever the earlier one failed of. (`spawn`
    /// marks it so; rows written before it did are marked here.)
    pub fn handle_failed(
        &self,
        parent_task: &str,
        lease: Option<&Lease>,
        now: &Timestamp,
    ) -> Result<FailureReport> {
        let mut report = FailureReport::default();
        let all = self.list_for_parent(parent_task)?;
        for (i, d) in all.iter().enumerate() {
            if d.status != DelegationStatus::Failed {
                continue;
            }
            if all[i + 1..].iter().any(|later| later.step_id == d.step_id) {
                self.supersede(&d.child_task, now)?;
                continue;
            }
            match d.failure_kind.as_str() {
                "transient" => {
                    let child = crate::store::TaskStore::new(self.db)
                        .get(&d.child_task)?
                        .ok_or_else(|| {
                            Error::NotFound(format!("child {} not found", d.child_task))
                        })?;
                    if child.retries < child.max_retries {
                        let new = self.respawn_branch(parent_task, &d.step_id, now)?;
                        report.respawned.push(new.child_task);
                    } else {
                        report.failed_branches.push(d.step_id.clone());
                        self.record_gap(parent_task, d, "暂时失败但重试已用完", lease, now)?;
                    }
                }
                "permanent" => {
                    report.failed_branches.push(d.step_id.clone());
                    self.record_gap(parent_task, d, "永久失败", lease, now)?;
                }
                _ => {
                    report.blocked_reason = Some(format!(
                        "分支 {} 需人工介入：{}",
                        d.step_id,
                        d.result.as_ref().map(|r| r.summary.as_str()).unwrap_or("")
                    ));
                }
            }
        }
        Ok(report)
    }

    /// Record a failed branch as an open item in the parent context,
    /// so the parent can finish with partial results and the gap is
    /// visible instead of silent. Optionally fails the bound step
    /// when the caller holds the parent lease.
    fn record_gap(
        &self,
        parent_task: &str,
        delegation: &Delegation,
        reason: &str,
        lease: Option<&Lease>,
        now: &Timestamp,
    ) -> Result<()> {
        let ts = to_rfc3339(now);
        let parent = parent_task.to_string();
        let step = delegation.step_id.clone();
        let note = format!("{}{reason}），其余分支的结果已合并", gap_prefix(&step));
        let lease = lease.cloned();
        self.db.transaction(|c| {
            let (mut ctx, has_ctx) = load_context(c, &parent)?;
            if !ctx.open_items.contains(&note) {
                ctx.open_items.push(note.clone());
            }
            save_context(c, &ctx, has_ctx, &ts)?;
            insert_event(c, &parent, "child_failed_branch", &step, &note, &ts)?;
            if let Some(l) = &lease {
                let (owner, generation): (String, i64) = c
                    .query_row(
                        "SELECT lease_owner, lease_generation FROM tasks WHERE id = ?1",
                        params![parent],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .db()?;
                if owner == l.owner && generation == l.generation as i64 {
                    let changed = c.execute(
                        "UPDATE task_steps SET status = 'failed', output = ?3, updated_at = ?4 WHERE task_id = ?1 AND step_id = ?2 AND status != 'done'",
                        params![parent, step, note, ts],
                    )
                    .db()?;
                    if changed > 0 {
                        insert_event(c, &parent, "step_failed", &step, &note, &ts)?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Re-spawn one failed branch: the old delegation is superseded
    /// (kept for audit) and a fresh child takes the same step, kind,
    /// title and budget. Every other branch is untouched. A step that
    /// already has a live child keeps it, exactly as it is.
    pub fn respawn_branch(
        &self,
        parent_task: &str,
        step_id: &str,
        now: &Timestamp,
    ) -> Result<Delegation> {
        // One transaction: a new child without its parameters would never run.
        self.db.transaction(|_| {
            let old = self
                .list_for_parent(parent_task)?
                .into_iter()
                .rfind(|d| d.step_id == step_id && d.status == DelegationStatus::Failed)
                .ok_or_else(|| {
                    Error::NotFound(format!("no failed delegation for {parent_task}/{step_id}"))
                })?;
            let child = crate::store::TaskStore::new(self.db)
                .get(&old.child_task)?
                .ok_or_else(|| Error::NotFound(format!("child {} not found", old.child_task)))?;
            self.supersede(&old.child_task, now)?;
            if let Some(live) = self.live_for_step(parent_task, step_id)? {
                return Ok(live);
            }
            let new = self.spawn(
                parent_task,
                step_id,
                ChildSpec::new(
                    &child.kind,
                    &child.title,
                    &child.owner,
                    child.max_model_calls,
                ),
                now,
            )?;
            // It is asked the same: the goal and its limits go along, what the
            // failed run found does not.
            let contexts = crate::context::TaskContextStore::new(self.db);
            if let Some(asked) = contexts.load(&old.child_task)? {
                let context = crate::context::TaskContext {
                    task_id: new.child_task.clone(),
                    goal: asked.goal,
                    constraints: asked.constraints,
                    ..Default::default()
                };
                contexts.save(&context, now)?;
            }
            // The re-run keeps the branch's execution parameters (driver,
            // source, world): without them the resident worker skips the
            // new child and the parent would wait for it forever.
            self.db
                .conn()
                .execute(
                    "INSERT OR IGNORE INTO task_run_params(task_id, payload_hash, params_json, created_at, updated_at) \
                     SELECT ?1, payload_hash, params_json, ?3, ?3 FROM task_run_params WHERE task_id = ?2",
                    params![new.child_task, old.child_task, to_rfc3339(now)],
                )
                .db()?;
            Ok(new)
        })
    }

    fn supersede(&self, child_task: &str, now: &Timestamp) -> Result<()> {
        self.db
            .conn()
            .execute(
                "UPDATE task_delegations SET status = 'superseded', updated_at = ?2 WHERE child_task = ?1",
                params![child_task, to_rfc3339(now)],
            )
            .db()?;
        Ok(())
    }

    /// Cancel every non-terminal child of a parent, recursively, and
    /// record it on the parent. A child's receipts and step records
    /// are untouched — an external action already submitted keeps its
    /// receipt for reconciliation.
    pub fn propagate_cancel(
        &self,
        parent_task: &str,
        note: &str,
        now: &Timestamp,
    ) -> Result<Vec<String>> {
        let mut cancelled = Vec::new();
        let store = crate::store::TaskStore::new(self.db);
        for d in self.list_for_parent(parent_task)? {
            if d.status.is_terminal() {
                continue;
            }
            let Some(child) = store.get(&d.child_task)? else {
                continue;
            };
            if child.status.is_terminal() {
                continue;
            }
            // Recurse first: grandchildren stop before their parent.
            let mut sub = self.propagate_cancel(&d.child_task, note, now)?;
            cancelled.append(&mut sub);
            store.cancel(&d.child_task, note, now)?;
            let ts = to_rfc3339(now);
            self.db
                .conn()
                .execute(
                    "UPDATE task_delegations SET status = 'cancelled', updated_at = ?2 WHERE child_task = ?1",
                    params![d.child_task, ts],
                )
                .db()?;
            cancelled.push(d.child_task.clone());
        }
        if !cancelled.is_empty() {
            crate::events::EventLog::new(self.db).append_control_event(
                parent_task,
                "children_cancelled",
                "",
                &format!(
                    "已取消 {} 个子任务：{}",
                    cancelled.len(),
                    cancelled.join("、")
                ),
                now,
            )?;
        }
        Ok(cancelled)
    }
}
