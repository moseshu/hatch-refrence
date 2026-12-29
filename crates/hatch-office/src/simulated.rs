//! Running an approved action inside a made-up world.

use hatch_core::Result;
use hatch_store::Db;
use hatch_tools::verification::{EffectContract, EvidenceCheck, StateReplacement};
use hatch_tools::{ActionExecutor, CurrentVersion, ExecContext, WriteTarget};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// An executor of a made-up world: what it reads and changes on this machine
/// is that world's data, never the user's.
pub struct SimulatedExecutor {
    inner: Arc<dyn ActionExecutor>,
    data: Arc<Db>,
}

impl SimulatedExecutor {
    pub fn new(inner: Arc<dyn ActionExecutor>, data: Arc<Db>) -> Self {
        SimulatedExecutor { inner, data }
    }

    fn within<'a>(&'a self, ctx: &ExecContext<'a>) -> ExecContext<'a> {
        ExecContext { db: &self.data, now: ctx.now, approval_id: ctx.approval_id, origin: ctx.origin, cancel: ctx.cancel }
    }
}

impl ActionExecutor for SimulatedExecutor {
    fn write_target(&self, payload: &Value) -> WriteTarget {
        self.inner.write_target(payload)
    }

    fn runs_with(&self, payload: &Value) -> Option<String> {
        self.inner.runs_with(payload)
    }

    fn kind(&self) -> &'static str {
        self.inner.kind()
    }

    fn permitted(&self, payload: &Value, ctx: &ExecContext) -> Result<()> {
        self.inner.permitted(payload, &self.within(ctx))
    }

    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
        self.inner.execute(payload, &self.within(ctx))
    }

    fn current_version(&self, payload: &Value, ctx: &ExecContext) -> CurrentVersion {
        self.inner.current_version(payload, &self.within(ctx))
    }

    fn version_after_refusal(&self, payload: &Value, ctx: &ExecContext, observed: Option<&Value>) -> CurrentVersion {
        self.inner.version_after_refusal(payload, &self.within(ctx), observed)
    }

    fn contract(&self) -> EffectContract {
        self.inner.contract()
    }

    fn state_replacement(&self, payload: &Value) -> Option<StateReplacement> {
        self.inner.state_replacement(payload)
    }

    fn correction_target(&self, payload: &Value) -> Option<Vec<String>> {
        self.inner.correction_target(payload)
    }

    fn verify(&self, payload: &Value, receipt: &str, ctx: &ExecContext) -> Result<EvidenceCheck> {
        self.inner.verify(payload, receipt, &self.within(ctx))
    }

    fn observe(&self, payload: &Value, receipt: &str, ctx: &ExecContext) -> Result<BTreeMap<String, Value>> {
        self.inner.observe(payload, receipt, &self.within(ctx))
    }
}
