//! Child-task execution parameters (P1): a child inherits its
//! parent's run parameters, re-derived for the child's own kind.
//! Split out of `task_run_params` so that file stays under the
//! line-count rule.

use super::task_routing::mode_for_kind;
use super::task_run_params::RunParams;
use hatch_core::time::Timestamp;
use hatch_core::{Error, Result};
use hatch_store::Db;
use hatch_tasks::{TaskContextStore, TaskStore};

/// Copy a parent task's execution parameters onto a child (task 7):
/// the world, source, account and scope stay the same, so the
/// resident worker can run the child with no further input. The
/// output dir stays unset, so the child gets its own per-task dir.
/// The mode is re-derived from the CHILD's kind (a brief child of a
/// delegate-join parent runs fixed-flow, not durable-subtasks), and
/// the ReAct caps reset to the runner defaults. The child's objective
/// ([`child_goal`]) is recorded as its goal, like a submitted one; its
/// prompt stays free for an instruction to the child itself, which then
/// cannot take the objective's place. The model-call budget is
/// the one the child was given when it was spawned, never the parent's:
/// the worker applies the stored parameters' budget on every run.
///
/// Delegating a step again finds the child it already has. That child
/// keeps its parameters: it may be at work, or run differently since.
pub(crate) fn inherit_params_for_child(
    db: &Db,
    parent_id: &str,
    child_id: &str,
    now: &Timestamp,
) -> Result<()> {
    if RunParams::load(db, child_id)?.is_some() {
        return Ok(());
    }
    let Some(mut params) = RunParams::load(db, parent_id)? else {
        return Ok(());
    };
    let child = TaskStore::new(db)
        .get(child_id)?
        .ok_or_else(|| Error::NotFound(format!("task {child_id} 不存在")))?;
    let (kind, title) = (child.kind.as_str(), child.title.as_str());
    let contexts = TaskContextStore::new(db);
    let mut context = contexts.load_or_default(child_id, "")?;
    context.goal = child_goal(db, parent_id, &params, title)?;
    params.prompt = None;
    params.kind = kind.to_string();
    params.title = title.to_string();
    params.out_dir = None;
    params.mode = mode_for_kind(kind)
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();
    params.max_model_calls = child.max_model_calls;
    params.react_max_steps = 0;
    params.react_max_tool_calls = 0;
    params.react_timeout_secs = 0;
    // The goal first: a child with parameters is never derived again.
    contexts.save(&context, now)?;
    params.save(db, child_id, now)?;
    Ok(())
}

/// What a child is asked to do: its own title. What the user asked of the
/// whole task (the goal, the instructions, the acceptance criteria) goes
/// along as background, because it may limit how every part is done.
fn child_goal(db: &Db, parent_id: &str, parent: &RunParams, title: &str) -> Result<String> {
    let (goal, acceptance) = TaskContextStore::new(db)
        .load(parent_id)?
        .map(|c| (c.goal, c.constraints))
        .unwrap_or_default();
    let instructions = parent.prompt.as_deref().unwrap_or_default();
    let mut shared = Vec::new();
    if !goal.trim().is_empty() && goal != title {
        shared.push(format!("整体目标：{goal}"));
    }
    if !instructions.trim().is_empty() && instructions != goal && instructions != title {
        shared.push(format!("共同要求：{instructions}"));
    }
    if !acceptance.is_empty() {
        shared.push(format!("整体验收标准：{}", acceptance.join("；")));
    }
    let mut text = title.to_string();
    if !shared.is_empty() {
        text.push_str(&format!(
            "\n\n以上是你负责的部分，只完成这一部分。它属于一项更大的任务，其余部分由别的子任务完成。\
             整个任务的说明如下，其中的限制同样适用于你：\n{}",
            shared.join("\n")
        ));
    }
    Ok(text)
}
