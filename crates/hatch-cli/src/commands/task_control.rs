//! Control plane for durable tasks (M1, §10.2): versioned mid-task
//! commands and cancel. The worker never watches these; the CLI
//! applies them to the ledger directly, and the worker picks the
//! effect up on its next run (it reads the task row before starting
//! each step).

use super::task_driver::Driver;
use super::task_run_failure::needs_replan;
use super::task_run_params::RunParams;
use super::task_version::{
    bump_version, check_expected_version, finalize_command, invalidate_older,
};
use hatch_core::time::Timestamp;
use hatch_core::{Error, Result};
use hatch_store::Db;
use hatch_tasks::{
    BlockedKind, DelegationStore, EventLog, ExecStatus, Task, TaskApprovals, TaskStore, UnitStore,
};

/// Apply a mid-task command (M1 §10.2): the command carries the
/// plan version the user saw. A version that already moved on is
/// rejected as expired (and recorded as rejected). A successful
/// command bumps the task's — and its plan's — version and
/// invalidates every approval bound to an older version, so an
/// invalidated approval can never trigger an action again.
///
/// The command's content (`summary`) is recorded, not applied:
/// changing what the steps do (a new recipient, a different meeting)
/// needs intent parsing + step editing, which is M5/M6 work. What
/// this does — and what the plan requires — is the version move and
/// the invalidation that makes old approvals safe.
pub fn apply_command(
    db: &Db,
    task_id: &str,
    expected_version: u64,
    summary: &str,
    user_id: &str,
    now: &Timestamp,
) -> Result<String> {
    let store = TaskStore::new(db);
    let task = store
        .get(task_id)?
        .ok_or_else(|| Error::NotFound(format!("task {task_id} 不存在")))?;
    check_expected_version(db, &task, expected_version, summary, user_id, now)?;
    let new_version = bump_version(
        db,
        task_id,
        expected_version,
        summary,
        user_id,
        "指令已应用",
        now,
    )?;
    let invalidated = finalize_command(
        db,
        task_id,
        expected_version,
        new_version,
        summary,
        user_id,
        "指令已应用",
        now,
    )?;
    Ok(format!(
        "指令已应用：task {task_id} 的计划 v{expected_version} → v{new_version}，{invalidated} 个旧审批已失效"
    ))
}

/// Cancel a task (M1): the task stops at its next model call or step
/// boundary, whichever comes first, and its pending/approved
/// approvals are invalidated, so a late approval cannot trigger an
/// action after the cancel.
pub fn cancel_task(db: &Db, task_id: &str, note: &str, now: &Timestamp) -> Result<String> {
    let store = TaskStore::new(db);
    let task = store.cancel(task_id, note, now)?;
    // `plan_version + 1` as the bound: a cancel invalidates every
    // approval the task ever bound, not just ones older than the
    // current version.
    let invalidated = invalidate_older(db, task_id, task.plan_version + 1, now)?;
    EventLog::new(db).append_control_event(
        task_id,
        "task_cancelled",
        "",
        &format!("任务已取消：{note}（{invalidated} 个审批已失效）"),
        now,
    )?;
    // Task 7: the cancel propagates to every non-terminal child,
    // recursively. A child's receipts and step records are untouched
    // — an external action already submitted keeps its receipt for
    // reconciliation.
    let children = DelegationStore::new(db).propagate_cancel(task_id, note, now)?;
    let mut msg = format!("task {} 已取消（{} 个审批已失效）", task.id, invalidated);
    if !children.is_empty() {
        msg.push_str(&format!("，{} 个子任务已取消", children.len()));
    }
    Ok(msg)
}

/// Pause a task (task 5): the task stops at its next model call or step
/// boundary, whichever comes first, and stays readable as blocked/paused until the
/// user resumes it with `task run --task` or `POST /v1/tasks/{id}/resume`
/// (which unblocks and continues from the breakpoint). Unlike
/// `cancel_task` this is not terminal, and it invalidates no approvals —
/// a hold, not a change of intent. A blocked task (e.g. waiting on
/// approval) cannot be paused — it claims no steps anyway — and neither
/// can a terminal one; both are refused by `TaskStore::pause`.
pub fn pause_task(db: &Db, task_id: &str, note: &str, now: &Timestamp) -> Result<String> {
    let store = TaskStore::new(db);
    let task = store.pause(task_id, note, now)?;
    let done = UnitStore::new(db)
        .list_steps(task_id)?
        .iter()
        .filter(|s| s.status == ExecStatus::Done)
        .count();
    EventLog::new(db).append_control_event(
        task_id,
        "task_paused",
        "",
        &format!("任务已暂停：{note}（{done} 个步骤已完成；用 task run --task {task_id} 或 POST /v1/tasks/{task_id}/resume 续跑）"),
        now,
    )?;
    Ok(format!(
        "task {} 已暂停（{} 个步骤已完成；用 task run --task {} 或 POST /v1/tasks/{}/resume 续跑）",
        task.id, done, task.id, task.id
    ))
}

/// Resume a paused task (P0 product closed loop): blocked/paused →
/// queued, so the resident worker claims it again via `start` and
/// continues from the breakpoint. A task blocked on an approval waits
/// for the approval, and a terminal task is refused by
/// `TaskStore::resume`.
#[cfg(test)]
pub fn resume_task(db: &Db, task_id: &str, note: &str, now: &Timestamp) -> Result<String> {
    resume_task_with_driver(db, task_id, note, None, now)
}

/// A task that stopped because nobody knows what an action did must not
/// run again before the user has said: name the action to settle.
fn refuse_unsettled(db: &Db, task: &Task) -> Result<()> {
    let linked: Vec<String> = TaskApprovals::new(db)
        .for_task(&task.id)?
        .into_iter()
        .map(|l| l.approval_id)
        .collect();
    let plan = format!("plan:{}", task.plan_id);
    let of_plan = |owner: &str| {
        !task.plan_id.is_empty()
            && owner
                .strip_prefix(plan.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
    };
    for u in hatch_plan::reconcile::unsettled(db)? {
        if linked.contains(&u.subject) || of_plan(&u.owner) {
            let how = match u.answer {
                Some(a) => format!("请先核实，再运行 `hatch approvals settle {} {a}`", u.subject),
                None => "它不能直接对账，请先恢复原始证据，或取消任务".to_string(),
            };
            return Err(Error::Conflict(format!(
                "task {} 的动作 {} 尚未了结，不能恢复（{}）：{how}",
                task.id, u.subject, u.state
            )));
        }
    }
    Ok(())
}

/// [`resume_task`], optionally recording the execution driver the user
/// chose (T02). A task held for confirmation cannot resume without
/// one, and the choice is refused anywhere else: it is a decision
/// about a held task, not a way to turn a running one real.
pub fn resume_task_with_driver(
    db: &Db,
    task_id: &str,
    note: &str,
    driver: Option<Driver>,
    now: &Timestamp,
) -> Result<String> {
    // One transaction: a refused resume leaves the driver, the history
    // and the task exactly as they were.
    db.transaction(|_| {
        let store = TaskStore::new(db);
        let held = store
            .get(task_id)?
            .ok_or_else(|| Error::NotFound(format!("task {task_id} 不存在")))?;
        if driver.is_none() && held.blocked_kind == BlockedKind::Confirm {
            return Err(Error::Invalid(format!(
                "task {task_id} 需要先确认执行驱动：恢复时指定 driver（live = 真实模型）"
            )));
        }
        if held.blocked_kind == BlockedKind::MissingInfo {
            refuse_unsettled(db, &held)?;
            if let Some(why) = needs_replan(db, &held, now)? {
                return Err(Error::Conflict(format!("task {task_id} 不能恢复：{why}")));
            }
        }
        // Refuses a task that is not blocked: its `blocked_kind` may
        // outlive the block (a cancel keeps it).
        let task = store.resume(task_id, note, now)?;
        if let Some(d) = driver {
            if !matches!(held.blocked_kind, BlockedKind::Confirm | BlockedKind::Model) {
                return Err(Error::Conflict(format!(
                    "task {task_id} 不在等待确认或等待模型，不能改执行驱动"
                )));
            }
            let mut params = RunParams::load(db, task_id)?.ok_or_else(|| {
                Error::Invalid(format!("task {task_id} 没有执行参数，请用 task run 运行"))
            })?;
            d.check(&params.kind, &params.source, params.world.is_some())?;
            params.driver = Some(d);
            // What the user submitted has not changed: the same request
            // must still find this task.
            params.update(db, task_id, now)?;
            EventLog::new(db).append_control_event(
                task_id,
                "driver_confirmed",
                "",
                &format!("执行驱动已确认为 {}", d.as_str()),
                now,
            )?;
        }
        let done = UnitStore::new(db)
            .list_steps(task_id)?
            .iter()
            .filter(|s| s.status == ExecStatus::Done)
            .count();
        EventLog::new(db).append_control_event(
            task_id,
            "task_resumed",
            "",
            &format!("任务已恢复：{note}（{done} 个步骤已完成；常驻 worker 将从断点续跑）"),
            now,
        )?;
        Ok(format!(
            "task {} 已恢复（{} 个步骤已完成；常驻 worker 将从断点续跑）",
            task.id, done
        ))
    })
}

/// Let a task that spent its model-call budget go on with a larger one
/// (`max_model_calls` in total, calls already made included).
pub fn resume_task_with_budget(
    db: &Db,
    task_id: &str,
    note: &str,
    max_model_calls: u64,
    now: &Timestamp,
) -> Result<String> {
    db.transaction(|_| {
        let store = TaskStore::new(db);
        let task = store
            .get(task_id)?
            .ok_or_else(|| Error::NotFound(format!("task {task_id} 不存在")))?;
        let used = UnitStore::new(db).total_model_calls(task_id)?;
        if task.max_model_calls == 0 || used < task.max_model_calls {
            return Err(Error::Conflict(format!(
                "task {task_id} 没有用完模型调用预算，不需要提高"
            )));
        }
        if max_model_calls <= used {
            return Err(Error::Invalid(format!(
                "task {task_id} 已用 {used} 次模型调用，新预算须大于它"
            )));
        }
        let mut params = RunParams::load(db, task_id)?.ok_or_else(|| {
            Error::Invalid(format!(
                "task {task_id} 没有执行参数，请用 `hatch task run --task {task_id} --max-model-calls {max_model_calls}` 运行"
            ))
        })?;
        store.requeue_with_budget(task_id, max_model_calls, note, now)?;
        // The worker applies the stored parameters' budget on each run.
        params.max_model_calls = max_model_calls;
        params.update(db, task_id, now)?;
        let msg = format!(
            "模型调用预算 {} → {max_model_calls}（已用 {used}），常驻 worker 将从断点续跑",
            task.max_model_calls
        );
        EventLog::new(db).append_control_event(task_id, "budget_raised", "", &msg, now)?;
        Ok(format!("task {task_id} 已恢复：{msg}"))
    })
}
