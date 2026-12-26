//! Who a task acts as, and on what.
//!
//! A task is run through a connector on one thing of its own: an
//! account, a fixture world, a repository, a database. What its model
//! decided and what the user approved was meant for that one, so work
//! left open may be carried on there and nowhere else, however much
//! later and by whatever process.
//!
//! Nothing here knows a connector. Each names the thing it works on in
//! a form that is equal exactly when the thing is the same; this module
//! compares names and refuses.

use hatch_core::time::Timestamp;
use hatch_core::{Error, Result};
use hatch_plan::{PlanStatus, PlanStore, StepStatus, PLAN_APPROVAL_KIND};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_store::Db;
use hatch_tasks::{ExecStatus, Task, TaskApprovals, UnitStore};
use std::fmt;

/// Recorded on the task as `<connector>:<subject>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    connector: String,
    /// Empty: not known, for a task from before it was recorded.
    subject: String,
}

impl Identity {
    pub(crate) fn new(connector: &str, subject: &str) -> Identity {
        Identity { connector: connector.into(), subject: subject.trim().into() }
    }

    /// Read back what [`fmt::Display`] wrote. `None` for a task that
    /// records no identity.
    pub(crate) fn parse(recorded: &str) -> Option<Identity> {
        let (connector, subject) = recorded.split_once(':')?;
        Some(Identity::new(connector, subject))
    }

    pub(crate) fn connector(&self) -> &str {
        &self.connector
    }

    pub(crate) fn subject(&self) -> Option<&str> {
        Some(self.subject.as_str()).filter(|subject| !subject.is_empty())
    }

    /// Whether work begun as `self` may go on as `run`. A record without a
    /// subject is completed by the run that names one; a run that cannot
    /// name its own never passes for one that is known.
    pub(crate) fn admits(&self, run: &Identity) -> bool {
        self.connector == run.connector && (self.subject.is_empty() || self.subject == run.subject)
    }
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.connector, self.subject)
    }
}

/// Refuse to go on as `run` while something begun as `recorded` is open: a
/// step that is not done, an approved plan, or an approval. A model's
/// decision is recorded before its calls run, so after a crash they are
/// still to be made, and there is no approval yet to show for them. A fixed
/// flow cut short has worked through part of what it reads.
pub(crate) fn refuse_open_work(
    db: &Db,
    task: &Task,
    recorded: &Identity,
    run: &Identity,
    now: &Timestamp,
) -> Result<()> {
    if recorded.admits(run) {
        return Ok(());
    }
    let units = UnitStore::new(db);
    for step in units.list_steps(&task.id)? {
        if step.status == ExecStatus::Done {
            continue;
        }
        let Some(unit) = units.latest_unit(&task.id, &step.step_id)? else {
            continue;
        };
        // Even with every call answered, a turn goes on from what it read.
        let unfinished = !unit.turn_id.is_empty()
            || !units.pending_calls(&task.id, unit.unit_seq)?.is_empty();
        if unfinished {
            return Err(Error::Invalid(format!(
                "task {} 的步骤「{}」已以 {recorded} 的身份开始但尚未完成，不能改用 {run}：请先按原身份继续运行，或取消任务后重新提交",
                task.id, step.title,
            )));
        }
    }
    if plan_under_way(db, task)? {
        return Err(Error::Invalid(format!(
            "task {} 的计划 {} 已以 {recorded} 的身份获批或开始执行但尚未完成，不能改用 {run}：请先按原身份继续运行，或取消任务后重新提交",
            task.id, task.plan_id,
        )));
    }
    let queue = ApprovalQueue::new(db);
    for link in TaskApprovals::new(db).for_task(&task.id)? {
        let Ok(approval) = queue.get(&link.approval_id) else {
            continue;
        };
        let open = match approval.status_at(now) {
            // Nobody agreed to the plan yet: whoever does, does so for the
            // identity the task has then.
            ApprovalStatus::Pending => approval.kind != PLAN_APPROVAL_KIND,
            ApprovalStatus::Approved | ApprovalStatus::NeedsReview => true,
            _ => false,
        };
        if open {
            return Err(Error::Invalid(format!(
                "task {} 的审批 {} 以 {recorded} 的身份提出且尚未了结，不能改用 {run}：请先处理该审批",
                task.id, approval.id,
            )));
        }
    }
    Ok(())
}

/// Whether the task's plan was approved, or got part of the way, and is not
/// finished. Its steps leave no turn and, between two of them, no open
/// approval. A replan asks for approval again with steps already done.
fn plan_under_way(db: &Db, task: &Task) -> Result<bool> {
    if task.plan_id.is_empty() {
        return Ok(false);
    }
    Ok(PlanStore::new(db).get(&task.plan_id)?.is_some_and(|plan| match plan.status {
        PlanStatus::Approved
        | PlanStatus::Executing
        | PlanStatus::Blocked
        | PlanStatus::NeedsReapproval => true,
        PlanStatus::PendingApproval => plan.steps.iter().any(|s| s.status != StepStatus::Pending),
        _ => false,
    }))
}
