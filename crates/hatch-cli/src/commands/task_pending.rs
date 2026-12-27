//! What a step's turn left for the user to decide.
//!
//! The runtime states which actions still await approval; the step delivers
//! what the model wrote. The two are kept apart: the statement is an event of
//! the task, the text is the step's result. As the text may speak of such an
//! action as done, one fixed line in it sends the reader to the approvals.

use hatch_agent::TurnReport;
use hatch_core::time::Timestamp;
use hatch_core::Result;
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_store::Db;
use hatch_tasks::{EventLog, Lease, TaskApprovals};

pub(crate) const AWAITING: &str = "awaiting_approval";

/// True whenever it is read: it speaks of the moment of writing.
const NOTE: &str =
    "> 完成这份内容时，还有事项等你批准或答复，相关动作当时都没有执行。正文如有不同说法，以审批列表为准。";

/// The text a step delivers, if the turn's answer was replaced by the
/// statement of what awaits approval.
pub(crate) fn delivered(report: &TurnReport) -> Option<String> {
    let body = report.withheld.as_deref()?;
    Some(format!("{}\n\n{NOTE}\n", body.trim_end()))
}

/// Record that statement. Call before completing the step.
pub(crate) fn record(
    db: &Db,
    task_id: &str,
    lease: &Lease,
    step_id: &str,
    report: &TurnReport,
    now: &Timestamp,
) -> Result<()> {
    if let (Some(_), Some(notice)) = (&report.withheld, &report.answer) {
        EventLog::new(db).append_event(task_id, lease, AWAITING, step_id, notice, now)?;
    }
    Ok(())
}

/// How many actions of the task the user has yet to approve or refuse.
pub(crate) fn undecided(db: &Db, task_id: &str) -> Result<usize> {
    let queue = ApprovalQueue::new(db);
    let mut n = 0;
    for a in TaskApprovals::new(db).for_task(task_id)? {
        if queue.get(&a.approval_id)?.status == ApprovalStatus::Pending {
            n += 1;
        }
    }
    Ok(n)
}
