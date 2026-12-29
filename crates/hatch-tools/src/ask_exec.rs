//! Executor for `ask_user` approvals.
//!
//! Answering a question has no side effect to perform — the answer
//! already travelled in the approval's `note`. This executor exists
//! so the generic approve path (CLI/API "approve" on the queue row,
//! worker recovery) settles the row cleanly instead of failing it
//! with "no executor configured": it echoes the note back as the
//! receipt, which is exactly what the waiting `ask_user` tool call
//! reads as the answer.

use crate::executors::{ActionExecutor, ExecContext};
use crate::verification::EffectContract;
use crate::write_gate::WriteTarget;
use hatch_core::Result;
use hatch_policy::ApprovalQueue;
use serde_json::Value;

pub struct AskUserExecutor;

impl ActionExecutor for AskUserExecutor {
    fn write_target(&self, _payload: &Value) -> WriteTarget {
        WriteTarget::Nothing
    }

    fn kind(&self) -> &'static str {
        crate::builtin::ask_user::ASK_KIND
    }

    fn execute(&self, _payload: &Value, ctx: &ExecContext) -> Result<String> {
        let a = ApprovalQueue::new(ctx.db).get(ctx.approval_id)?;
        if a.note.trim().is_empty() {
            Ok("用户已确认，未给出具体选项".into())
        } else {
            Ok(a.note)
        }
    }

    fn contract(&self) -> EffectContract {
        EffectContract::ReadOnly
    }
}

#[cfg(test)]
#[path = "../tests/unit/ask_exec.rs"]
mod tests;
