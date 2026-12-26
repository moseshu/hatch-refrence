//! What a task delivered without.
//!
//! A step may finish although part of its work failed: what it did get
//! is worth delivering, but the user must be told what is missing and
//! why. A step records its gaps before it completes; the delivered
//! file, the completion notice and the task card all read them here.

use hatch_core::time::Timestamp;
use hatch_core::Result;
use hatch_store::Db;
use hatch_tasks::{DelegationStatus, DelegationStore, EventLog, Lease, TaskStore};

const GAP: &str = "result_gap";

/// Record what the running step could not do. Call before completing the
/// step, so a crash in between redoes it instead of losing them.
pub(crate) fn record(
    db: &Db,
    task_id: &str,
    lease: &Lease,
    step_id: &str,
    gaps: &[String],
    now: &Timestamp,
) -> Result<()> {
    for gap in gaps {
        EventLog::new(db).append_event(task_id, lease, GAP, step_id, gap, now)?;
    }
    Ok(())
}

/// The gaps in what the task has now: those of each step's last run, and
/// those of the subtasks its result is made of: what a finished one lacked,
/// and all of one that failed and was not delegated again.
pub(crate) fn of_task(db: &Db, task_id: &str) -> Result<Vec<String>> {
    let mut own: Vec<(String, String)> = Vec::new();
    for e in EventLog::new(db).events_since(task_id, 0, i64::MAX as usize)? {
        match e.kind.as_str() {
            // The step is done over: what it lacked before may be there now.
            "step_started" => own.retain(|(step, _)| *step != e.step_id),
            GAP => own.push((e.step_id, e.detail)),
            _ => {}
        }
    }
    let mut gaps: Vec<String> = own.into_iter().map(|(_, gap)| gap).collect();
    for d in DelegationStore::new(db).list_for_parent(task_id)? {
        let lacking = match d.status {
            DelegationStatus::Done | DelegationStatus::Consumed => of_task(db, &d.child_task)?,
            DelegationStatus::Failed => {
                vec![format!("没有完成：{}", d.result.map(|r| r.summary).unwrap_or_default())]
            }
            _ => continue,
        };
        let title = TaskStore::new(db).get(&d.child_task)?.map(|t| t.title).unwrap_or_default();
        gaps.extend(lacking.iter().map(|gap| format!("子任务「{title}」：{gap}")));
    }
    Ok(gaps)
}

/// `content` followed by what it lacks, for the file the user gets.
pub(crate) fn append_to(content: String, gaps: &[String]) -> String {
    if gaps.is_empty() {
        return content;
    }
    let mut out = content;
    out.push_str("\n\n## 结果不完整\n\n");
    for gap in gaps {
        out.push_str(&format!("- {gap}\n"));
    }
    out
}
