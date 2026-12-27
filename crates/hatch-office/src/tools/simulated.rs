//! The tools of a made-up world.

use super::office_tools;
use hatch_core::Result;
use hatch_llm::ToolSpec;
use hatch_policy::{ActionClass, NewApproval};
use hatch_store::Db;
use hatch_tools::builtin::{ask_user, memory, web};
use hatch_tools::{PlannedAction, Registry, Tool, ToolContext, ToolOutput};
use serde_json::Value;
use std::sync::Arc;

/// `ctx` for a call that reads `db`.
fn reading<'a>(ctx: &ToolContext, db: &'a Db) -> ToolContext<'a> {
    ToolContext {
        db,
        now: ctx.now,
        tz: ctx.tz,
        user_email: ctx.user_email.clone(),
        user_name: ctx.user_name.clone(),
        origin: ctx.origin.clone(),
        turn_id: ctx.turn_id.clone(),
        tainted: ctx.tainted,
        call_id: ctx.call_id.clone(),
        cancel: ctx.cancel.clone(),
        intent_review: None,
    }
}

/// A tool of a made-up world: it reads and writes that world's data, while
/// what it asks for is decided and recorded where the caller works.
struct Simulated {
    inner: Arc<dyn Tool>,
    data: Arc<Db>,
}

impl Tool for Simulated {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }

    fn class(&self) -> ActionClass {
        self.inner.class()
    }

    fn name(&self) -> String {
        self.inner.name()
    }

    fn plan(&self, args: &Value, ctx: &ToolContext) -> Result<PlannedAction> {
        self.inner.plan(args, ctx)
    }

    fn call(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput> {
        self.inner.call(args, &reading(ctx, &self.data))
    }

    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> Result<Option<NewApproval>> {
        self.inner.to_approval(args, ctx)
    }

    fn subject(&self) -> String {
        self.inner.subject()
    }

    fn version(&self) -> String {
        self.inner.version()
    }
}

/// The tools of a task over a fixture world, whose mail, calendar and memory
/// are in `data`. The user's own memory and scheduled jobs are not offered.
pub fn simulated_registry(data: &Arc<Db>) -> Registry {
    let own: [Arc<dyn Tool>; 3] =
        [Arc::new(memory::MemorySearch), Arc::new(memory::MemoryAdd), Arc::new(memory::MemoryExplain)];
    own.into_iter()
        .chain(office_tools())
        .map(|inner| Arc::new(Simulated { inner, data: Arc::clone(data) }) as Arc<dyn Tool>)
        .fold(Registry::new(), Registry::with)
        .with(Arc::new(ask_user::AskUser))
        .with(Arc::new(web::ApprovalStatusTool))
}

#[cfg(test)]
#[path = "../../tests/unit/simulated_tools.rs"]
mod tests;
