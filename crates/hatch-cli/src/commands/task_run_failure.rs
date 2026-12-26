//! What happens to a task whose run ended in an error.
//!
//! The run is over and nobody owns the task any more, so it must not
//! stay `running` until the watchdog guesses that a process crashed.
//! [`settle_failed_run`] records the real reason at once: an error
//! that may pass waits for a retry (within the task's retry budget),
//! one that cannot pass fails the task and tells the user, and an
//! unknown outside effect stops for a human.

use super::task_plan_mirror::fail_task;
use super::task_worker::notify_task;
use hatch_core::time::Timestamp;
use hatch_core::{Error, Result};
use hatch_policy::{ApprovalQueue, ApprovalStatus, Priority};
use hatch_store::Db;
use hatch_tasks::{
    BlockedKind, EventLog, ExecStatus, Lease, Task, TaskApprovals, TaskRunParams, TaskStatus,
    TaskStore, UnitStore,
};
use std::collections::BTreeMap;

/// The longest reason stored on the task: provider errors may carry a
/// whole response body.
const MAX_REASON_CHARS: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// Try again, while the retry budget lasts.
    Retry,
    /// The same run would fail the same way.
    Fail,
    /// Something outside may have changed: never repeat it unasked.
    Human,
}

pub(crate) fn next_for(err: &Error) -> Next {
    match err {
        Error::UnknownOutcome(_) | Error::PartiallyApplied(_) => Next::Human,
        // The router already retried and tried every configured model;
        // its text starts with the error kind (`LlmError`'s Display).
        Error::Model(m) if m.starts_with("Permanent") || m.starts_with("ContextOverflow") => {
            Next::Fail
        }
        Error::Config(_)
        | Error::Denied(_)
        | Error::SecretRejected(_)
        // A run that hit its own bounds would spend them all again.
        | Error::Cancelled(_) => Next::Fail,
        _ => Next::Retry,
    }
}

/// The step whose approval ended without running (rejected, expired,
/// withdrawn) in the task's current plan version, and how it ended. The
/// plan keeps such a step bound to that approval, so running it again
/// changes nothing: only a new plan version asks again.
fn ended_approval(db: &Db, task: &Task, now: &Timestamp) -> Result<Option<(String, String)>> {
    if task.plan_id.is_empty() {
        return Ok(None);
    }
    // Oldest first: the last approval of a step is the one it is bound to.
    let mut last: BTreeMap<String, String> = BTreeMap::new();
    for link in TaskApprovals::new(db).for_task(&task.id)? {
        if link.plan_version == task.plan_version && link.step_id != "plan" {
            last.insert(link.step_id, link.approval_id);
        }
    }
    let queue = ApprovalQueue::new(db);
    for (step, id) in last {
        let Ok(approval) = queue.get(&id) else {
            continue;
        };
        let how = match approval.status_at(now) {
            ApprovalStatus::Rejected => "被拒绝",
            ApprovalStatus::Expired => "过期",
            ApprovalStatus::Invalidated => "失效",
            _ => continue,
        };
        return Ok(Some((step, format!("审批 {id} 已{how}"))));
    }
    Ok(None)
}

/// Why resuming `task` as it stands would only stop it again, with the
/// command that helps; `None` = it may resume.
pub(crate) fn needs_replan(db: &Db, task: &Task, now: &Timestamp) -> Result<Option<String>> {
    Ok(ended_approval(db, task, now)?.map(|(step, why)| {
        format!(
            "步骤 {step} 的{why}，直接恢复不会重新申请：请先运行 `hatch task replan {id} --expected-version {v} --steps {step} --reason <原因>` 重做该步骤，再运行 `hatch task resume {id}`",
            id = task.id,
            v = task.plan_version,
        )
    }))
}

/// Stop the task for a human: block it with the reason and how to go
/// on, and tell the user. Returns the text shown. Only the user's
/// resume continues it.
pub(crate) fn block_for_human(
    db: &Db,
    task_id: &str,
    lease: &Lease,
    reason: &str,
    tz: &chrono_tz::Tz,
    now: &Timestamp,
) -> Result<String> {
    let store = TaskStore::new(db);
    let task = store
        .get(task_id)?
        .ok_or_else(|| Error::NotFound(format!("task {task_id} 不存在")))?;
    let how = needs_replan(db, &task, now)?
        .unwrap_or_else(|| format!("处理后运行 `hatch task resume {task_id}` 继续"));
    let note = format!("{reason}（{how}；不再需要请取消）");
    store.block(task_id, Some(lease), BlockedKind::MissingInfo, &note, now)?;
    notify_task(
        db,
        task_id,
        "blocked",
        Priority::High,
        &format!("任务《{}》已停下：{note}", task.title),
        // Per run: stopping again after a resume is news again.
        &format!("task:{task_id}:blocked:{}", lease.generation),
        *tz,
        now,
    );
    Ok(note)
}

/// Let a task that spent its model-call budget wait for the user, and
/// tell them: nothing continues it until they raise the budget.
pub(crate) fn wait_for_budget(
    db: &Db,
    task: &Task,
    lease: &Lease,
    reason: &str,
    tz: &chrono_tz::Tz,
    now: &Timestamp,
) -> Result<()> {
    let id = &task.id;
    // Without stored parameters no worker but `task run` can take it.
    let command = match TaskRunParams::new(db).get(id)? {
        Some(_) => format!("hatch task resume {id} --max-model-calls <更大的值>"),
        None => format!("hatch task run --task {id} --max-model-calls <更大的值>"),
    };
    let note = format!("{reason}（不会自动继续：提高预算请运行 `{command}`，不再需要请取消）");
    TaskStore::new(db).wait(id, Some(lease), &note, now)?;
    notify_task(
        db,
        id,
        "budget",
        Priority::High,
        &format!("任务《{}》已停下：{note}", task.title),
        &format!("task:{id}:budget:{}", lease.generation),
        *tz,
        now,
    );
    Ok(())
}

/// Settle the task of a failed run. A task the runner already settled
/// (failed, blocked, paused, cancelled), or that someone else took
/// over, is left alone. Best-effort: the caller still reports the
/// original error. Returns whether the task now waits for a larger budget.
pub(crate) fn settle_failed_run(
    db: &Db,
    task_id: &str,
    lease: &Lease,
    err: &Error,
    tz: &chrono_tz::Tz,
    now: &Timestamp,
) -> bool {
    let store = TaskStore::new(db);
    let Ok(Some(task)) = store.get(task_id) else {
        return false;
    };
    if task.status != TaskStatus::Running || task.lease().as_ref() != Some(lease) {
        return false;
    }
    let reason = reason_text(err);
    let budget_spent = UnitStore::new(db)
        .total_model_calls(task_id)
        .ok()
        .filter(|used| task.max_model_calls > 0 && *used >= task.max_model_calls);
    let out_of_calls = matches!(err, Error::Model(m) if m.starts_with("Budget"));
    let kind = if budget_spent.is_some() && out_of_calls { "budget_exceeded" } else { "run_failed" };
    let _ = EventLog::new(db).append_event(task_id, lease, kind, "", &reason, now);
    match next_for(err) {
        Next::Retry if budget_spent.is_some() => {
            let used = budget_spent.unwrap_or_default();
            let reason = format!(
                "{reason}；已用 {used} 次模型调用，达到预算 {}",
                task.max_model_calls
            );
            return wait_for_budget(db, &task, lease, &reason, tz, now).is_ok();
        }
        Next::Retry if task.retries < task.max_retries => {
            let note = format!(
                "{reason}（稍后自动重试，已重试 {}/{} 次）",
                task.retries, task.max_retries
            );
            let _ = store.wait(task_id, Some(lease), &note, now);
        }
        Next::Human => {
            let reason = format!("外部结果不明，请人工核查，不会自动重试：{reason}");
            let _ = block_for_human(db, task_id, lease, &reason, tz, now);
        }
        _ => {
            // Close the step that was running, so the plan card shows
            // where it failed.
            let units = UnitStore::new(db);
            for step in units.list_steps(task_id).unwrap_or_default() {
                if step.status == ExecStatus::Running {
                    let _ = units.complete_step(
                        task_id,
                        lease,
                        &step.step_id,
                        ExecStatus::Failed,
                        &reason,
                        now,
                    );
                }
            }
            let _ = fail_task(db, &store, task_id, lease, &reason, tz, now);
        }
    }
    false
}

/// The error as shown to the user: no secrets, bounded length.
fn reason_text(err: &Error) -> String {
    let text = hatch_core::secrets::redact(&err.to_string());
    if text.chars().count() <= MAX_REASON_CHARS {
        return text;
    }
    let mut cut: String = text.chars().take(MAX_REASON_CHARS).collect();
    cut.push('…');
    cut
}
