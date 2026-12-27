//! Why a `waiting` task waits. The resident worker claims by this rule
//! and the task view reports it, so what a client is told is what will
//! happen.

use super::task_run_params::RunParams;
use hatch_core::Result;
use hatch_store::Db;
use hatch_tasks::{Task, TaskRunParams, UnitStore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitReason {
    /// The resident worker runs it again on its own.
    Retry,
    /// Its model-call budget is spent: only a larger one lets it go on.
    Budget,
    /// Its retries are used up. Pausing and resuming it queues it again,
    /// which counts no retry.
    RetriesExhausted,
    /// It has no parameters the worker could run it with, so resuming it
    /// changes nothing.
    NotRunnable,
}

impl WaitReason {
    pub fn as_str(self) -> &'static str {
        match self {
            WaitReason::Retry => "retry",
            WaitReason::Budget => "budget",
            WaitReason::RetriesExhausted => "retries_exhausted",
            WaitReason::NotRunnable => "not_runnable",
        }
    }
}

/// The reason for a task that is `waiting`; meaningless for any other. A
/// store that cannot be read is an error, never a reason.
pub(crate) fn wait_reason(db: &Db, task: &Task) -> Result<WaitReason> {
    // First: without parameters a larger budget is refused as well.
    // Parameters that do not parse stop the worker just the same.
    let stored = TaskRunParams::new(db).get(&task.id)?;
    if !stored.is_some_and(|r| RunParams::from_record(&r).is_ok()) {
        return Ok(WaitReason::NotRunnable);
    }
    if UnitStore::new(db).budget_spent(task)? {
        return Ok(WaitReason::Budget);
    }
    Ok(if task.retries >= task.max_retries {
        WaitReason::RetriesExhausted
    } else {
        WaitReason::Retry
    })
}
