//! What a task's model is asked to do.
//!
//! Every runner that hands a task to a model asks here, so no flow can
//! put a stock instruction in the place of what the user wanted.

use hatch_core::Result;
use hatch_store::Db;
use hatch_tasks::{TaskContext, TaskContextStore};

/// The form of a brief, whatever it is about.
const BRIEF_FORM: &str = "结果整理成简报，每条注明来源邮件。";

/// A brief over a real mailbox when nobody said what it is about.
const RECENT_MAIL: &str = "把最近邮件里的决定整理成简报，每条注明来源邮件";

/// The goal the user submitted, with the instruction `given` for carrying
/// it out: neither stands in for the other. `None` when there is neither.
pub(crate) fn of_task(db: &Db, task_id: &str, given: Option<&str>) -> Result<Option<String>> {
    Ok(combine(&context(db, task_id)?, given))
}

/// The same for a brief, which also has a form, and whose turn has no
/// other way to learn the acceptance criteria. `None` leaves a fixture
/// world its own question.
pub(crate) fn of_brief(
    db: &Db,
    task_id: &str,
    given: Option<&str>,
    source: &str,
) -> Result<Option<String>> {
    let context = context(db, task_id)?;
    let Some(mut text) = combine(&context, given) else {
        return Ok((source == "gmail").then(|| RECENT_MAIL.to_string()));
    };
    if !context.goal.trim().is_empty() {
        text.push_str(&format!("\n\n{BRIEF_FORM}"));
    }
    if !context.constraints.is_empty() {
        text.push_str(&format!("\n验收标准：{}", context.constraints.join("；")));
    }
    Ok(Some(text))
}

fn context(db: &Db, task_id: &str) -> Result<TaskContext> {
    TaskContextStore::new(db).load_or_default(task_id, "")
}

fn combine(context: &TaskContext, given: Option<&str>) -> Option<String> {
    let goal = context.goal.trim();
    let given = given.map(str::trim).unwrap_or_default();
    match (goal.is_empty(), given.is_empty()) {
        (true, true) => None,
        (false, true) => Some(goal.to_string()),
        (true, false) => Some(given.to_string()),
        // A task submitted without an instruction may record its goal as one.
        (false, false) if given == goal => Some(goal.to_string()),
        (false, false) => Some(format!("{goal}\n\n执行要求：{given}")),
    }
}
