//! Durable execution units (M0): the recoverable step record.
//!
//! One `task_steps` row per plan step (see [`crate::steps`]); one
//! `task_units` row per model decision batch inside a step; one
//! `task_unit_results` row per dispatched call. A call is complete iff
//! its result row exists, so a killed worker resumes exactly the calls
//! without results — request and observation stay paired, and a re-run
//! never re-executes a call that already produced a result. The event
//! log itself lives in [`crate::events::EventLog`]; the resume side
//! lives in [`crate::recovery`].
//!
//! Every write is lease-guarded: the guard UPDATE on `tasks` (status =
//! 'running' AND owner AND generation) runs in the same transaction
//! as the write, so a stale owner matches zero rows and writes nothing.

use crate::task::{Lease, Task};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_store::{params, Db, DbResultExt, OptionalExtension};
use serde::{Deserialize, Serialize};

/// Status of a step or a unit. `Pending` → `Running` → `Done`/`Failed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecStatus {
    Pending,
    Running,
    Done,
    Failed,
}

impl ExecStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ExecStatus::Pending => "pending",
            ExecStatus::Running => "running",
            ExecStatus::Done => "done",
            ExecStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> ExecStatus {
        match s {
            "running" => ExecStatus::Running,
            "done" => ExecStatus::Done,
            "failed" => ExecStatus::Failed,
            _ => ExecStatus::Pending,
        }
    }
}

/// One call in a unit's decision batch: the model asked for this tool
/// with these arguments. The id is stable (model-issued `call_id`, or
/// the worker's own id for workflow calls), so a retry of the same
/// batch addresses the same calls.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnitCallSpec {
    pub id: String,
    pub tool: String,
    pub arguments: serde_json::Value,
}

/// One row of `task_units`: one model decision batch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecUnit {
    pub task_id: String,
    pub unit_seq: i64,
    pub step_id: String,
    pub calls: Vec<UnitCallSpec>,
    pub status: ExecStatus,
    /// Calls made to a model: what the task's budget is for.
    pub model_calls: u64,
    pub tool_calls: u64,
    pub created_at: String,
    pub updated_at: String,
    /// v24 turn context persisted with the decision batch: the
    /// stable turn id, the digest of the turn's intent text, and
    /// whether the context was already tainted when the batch was
    /// decided. Empty `turn_id` = pre-v24 record (context missing;
    /// the resume path must not reuse verdicts for those).
    pub turn_id: String,
    pub intent_digest: String,
    /// The composed intent text the digest is of (user message plus
    /// `ask_user` clarifications so far). Empty on records written
    /// before this field existed; resume then falls back to the raw
    /// prompt, as before.
    pub intent_text: String,
    pub batch_taint: bool,
    /// v27: the in-turn step index of the decision batch this unit
    /// records. -1 means a record written before this field
    /// existed; a real step is never negative. Together with
    /// `turn_id` it is the batch identity reuse keys on — call ids
    /// alone cannot identify a batch (see `record_turn_event`).
    pub batch_step: i64,
    /// v28: the origin the turn dispatched with (`chat:<session>`
    /// or an explicit config origin). Resume dispatches under this
    /// origin, not the resume path's old `task:<unit_seq>`
    /// invention: the question idempotency key, the clarification
    /// reader and the browser owner check all key on origin, so a
    /// different origin on resume would re-ask an answered question
    /// and refuse the turn's browser session. Empty on records
    /// written before this field existed; task chat resumes use
    /// the associated session.
    pub origin: String,
    /// v33: calls the offline script answered in a model's place.
    pub simulated_calls: u64,
}

/// The turn context a decision batch is recorded with (v24).
#[derive(Clone, Debug, Default)]
pub struct UnitContext {
    pub turn_id: String,
    pub intent_digest: String,
    pub intent_text: String,
    pub batch_taint: bool,
    /// v27: the in-turn step index of the decision batch (the
    /// `step` of the `StepEvent::Decision` that produced it).
    /// `Default` is 0, the first step; direct `begin_unit`
    /// callers that carry no decision use the default.
    pub batch_step: i64,
    /// v28: the origin the turn dispatched with. Empty when the
    /// caller does not know it (workflow steps, old records).
    pub origin: String,
    /// The offline script decided this batch. That call is put down with
    /// the batch, so a process that dies next leaves it on record.
    pub simulated: bool,
}

/// One row of `task_unit_results`: the observation for one call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnitCall {
    pub task_id: String,
    pub unit_seq: i64,
    pub call_id: String,
    pub tool: String,
    pub content: String,
    pub trust: String,
    pub created_at: String,
}

const UNIT_COLS: &str = "task_id, unit_seq, step_id, calls_json, status, model_calls, tool_calls, created_at, updated_at, turn_id, intent_digest, intent_text, batch_taint, batch_step, origin, simulated_calls";
pub(crate) const RESULT_COLS: &str = "task_id, unit_seq, call_id, tool, content, trust, created_at";

fn unit_row(r: &hatch_store::Row) -> hatch_store::rusqlite::Result<ExecUnit> {
    Ok(ExecUnit {
        task_id: r.get(0)?,
        unit_seq: r.get(1)?,
        step_id: r.get(2)?,
        calls: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
        status: ExecStatus::parse(&r.get::<_, String>(4)?),
        model_calls: r.get::<_, i64>(5)? as u64,
        tool_calls: r.get::<_, i64>(6)? as u64,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
        turn_id: r.get(9)?,
        intent_digest: r.get(10)?,
        intent_text: r.get(11)?,
        batch_taint: r.get::<_, i64>(12)? != 0,
        batch_step: r.get(13)?,
        origin: r.get(14)?,
        simulated_calls: r.get::<_, i64>(15)? as u64,
    })
}

pub(crate) fn result_row(r: &hatch_store::Row) -> hatch_store::rusqlite::Result<UnitCall> {
    Ok(UnitCall {
        task_id: r.get(0)?,
        unit_seq: r.get(1)?,
        call_id: r.get(2)?,
        tool: r.get(3)?,
        content: r.get(4)?,
        trust: r.get(5)?,
        created_at: r.get(6)?,
    })
}

/// The step id of the calls a run made that no unit has recorded yet.
const USAGE_STEP: &str = "usage";

/// The run those calls belong to. Every claim has its own generation.
fn run_origin(lease: &Lease) -> String {
    format!("run:{}", lease.generation)
}

pub struct UnitStore<'a> {
    db: &'a Db,
}

impl<'a> UnitStore<'a> {
    pub fn new(db: &'a Db) -> Self {
        UnitStore { db }
    }

    pub(crate) fn db(&self) -> &Db {
        self.db
    }

    /// One unit by `(task_id, unit_seq)` (resume side, see `recovery`).
    pub fn get_unit(&self, task_id: &str, unit_seq: i64) -> Result<Option<ExecUnit>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {UNIT_COLS} FROM task_units WHERE task_id = ?1 AND unit_seq = ?2"
            ))
            .db()?;
        st.query_row(params![task_id, unit_seq], unit_row)
            .optional()
            .db()
    }

    /// Total model calls recorded across all units of a task (M1:
    /// what the budget check and `task show` read — the worker sums
    /// finished units, so a resumed run never loses its history).
    /// What the offline script answered is not among them.
    pub fn total_model_calls(&self, task_id: &str) -> Result<u64> {
        self.total(task_id, "model_calls")
    }

    /// Whether the task has used up its model-call budget: it goes on only
    /// once the user raises it. Never for a task without one (0).
    pub fn budget_spent(&self, task: &Task) -> Result<bool> {
        Ok(task.max_model_calls > 0
            && self.total_model_calls(&task.id)? >= task.max_model_calls)
    }

    /// Total calls the offline script answered for a task. No model was
    /// asked, so they cost nothing and no budget applies to them.
    pub fn total_simulated_calls(&self, task_id: &str) -> Result<u64> {
        self.total(task_id, "simulated_calls")
    }

    /// The part of [`Self::total_model_calls`] recorded before the two were
    /// kept apart, for which nobody can tell whether a model was asked.
    pub fn total_undetermined_calls(&self, task_id: &str) -> Result<u64> {
        self.total(task_id, "undetermined_calls")
    }

    fn total(&self, task_id: &str, column: &'static str) -> Result<u64> {
        let conn = self.db.conn();
        let total: i64 = conn
            .query_row(
                &format!("SELECT COALESCE(SUM({column}), 0) FROM task_units WHERE task_id = ?1"),
                params![task_id],
                |r| r.get(0),
            )
            .db()?;
        Ok(total as u64)
    }

    /// Record one model call of the run holding `lease`, before the call
    /// is made: a process that dies at any later point has it on record.
    /// Returns false, and records nothing, once the task's budget is spent.
    /// A run that no longer holds the task (cancelled, paused, taken over)
    /// gets [`Error::Cancelled`]: it has no business calling a model.
    ///
    /// The run's calls stay on a finished unit under a step id of their
    /// own, which no step ever resumes from, until [`Self::finish_unit`]
    /// moves them to the unit that used them. The task's total counts each
    /// call once throughout.
    pub fn reserve_model_call(&self, task_id: &str, lease: &Lease, now: &Timestamp) -> Result<bool> {
        let (run, ts) = (run_origin(lease), to_rfc3339(now));
        self.db.transaction(|c| {
            let holds: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND status = 'running' AND lease_owner = ?2 AND lease_generation = ?3)",
                    params![task_id, lease.owner, lease.generation as i64],
                    |r| r.get(0),
                )
                .db()?;
            if !holds {
                return Err(Error::Cancelled(format!(
                    "task {task_id} 已取消、暂停或被接管，不再调用模型"
                )));
            }
            let allowed: bool = c
                .query_row(
                    "SELECT max_model_calls = 0 OR max_model_calls > (SELECT COALESCE(SUM(model_calls), 0) FROM task_units WHERE task_id = ?1) FROM tasks WHERE id = ?1",
                    params![task_id],
                    |r| r.get(0),
                )
                .db()?;
            if !allowed {
                return Ok(false);
            }
            let known = c
                .execute(
                    "UPDATE task_units SET model_calls = model_calls + 1, updated_at = ?4 WHERE task_id = ?1 AND step_id = ?2 AND origin = ?3",
                    params![task_id, USAGE_STEP, run, ts],
                )
                .db()?;
            if known == 0 {
                c.execute(
                    "INSERT INTO task_units(task_id, unit_seq, step_id, calls_json, status, model_calls, tool_calls, created_at, updated_at, origin) SELECT ?1, COALESCE(MAX(unit_seq), 0) + 1, ?2, '[]', ?5, 1, 0, ?4, ?4, ?3 FROM task_units WHERE task_id = ?1",
                    params![task_id, USAGE_STEP, run, ts, ExecStatus::Done.as_str()],
                )
                .db()?;
            }
            Ok(true)
        })
    }

    /// The lease guard, inside a transaction: proves the caller still
    /// owns this running task. Zero rows = stale lease or wrong state.
    /// `pub(crate)` so the step impl (`steps.rs`) shares the one guard.
    pub(crate) fn guard(
        c: &hatch_store::Connection,
        task_id: &str,
        lease: &Lease,
        now: &str,
    ) -> Result<()> {
        let changed = c
            .execute(
                "UPDATE tasks SET updated_at = ?2 WHERE id = ?1 AND status = 'running' AND lease_owner = ?3 AND lease_generation = ?4",
                params![task_id, now, lease.owner, lease.generation as i64],
            )
            .db()?;
        if changed == 0 {
            return Err(Error::Invalid(format!(
                "task {task_id} 的租约已失效或已被他人接管，不能写入执行记录"
            )));
        }
        Ok(())
    }

    /// Start a unit for `step_id`: the model decision batch. The
    /// sequence is per task (`MAX(unit_seq) + 1`); a caller that resumes
    /// reuses `latest_unit` instead of starting a new one.
    pub fn begin_unit(
        &self,
        task_id: &str,
        lease: &Lease,
        step_id: &str,
        calls: &[UnitCallSpec],
        ctx: &UnitContext,
        now: &Timestamp,
    ) -> Result<ExecUnit> {
        let ts = to_rfc3339(now);
        let calls_json = serde_json::to_string(calls).unwrap_or_else(|_| "[]".into());
        let seq = self.db.transaction(|c| {
            Self::guard(c, task_id, lease, &ts)?;
            let seq: i64 = c
                .query_row(
                    "SELECT COALESCE(MAX(unit_seq), 0) + 1 FROM task_units WHERE task_id = ?1",
                    params![task_id],
                    |r| r.get(0),
                )
                .db()?;
            c.execute(
                "INSERT INTO task_units(task_id, unit_seq, step_id, calls_json, status, model_calls, tool_calls, created_at, updated_at, turn_id, intent_digest, intent_text, batch_taint, batch_step, origin, simulated_calls) VALUES(?1,?2,?3,?4,'pending',0,0,?5,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![task_id, seq, step_id, calls_json, ts, ctx.turn_id, ctx.intent_digest, ctx.intent_text, ctx.batch_taint as i64, ctx.batch_step, ctx.origin, ctx.simulated as i64],
            )
            .db()?;
            Ok(seq)
        })?;
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {UNIT_COLS} FROM task_units WHERE task_id = ?1 AND unit_seq = ?2"
            ))
            .db()?;
        st.query_row(params![task_id, seq], unit_row).db()
    }

    pub fn latest_unit(&self, task_id: &str, step_id: &str) -> Result<Option<ExecUnit>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {UNIT_COLS} FROM task_units WHERE task_id = ?1 AND step_id = ?2 ORDER BY unit_seq DESC LIMIT 1"
            ))
            .db()?;
        st.query_row(params![task_id, step_id], unit_row)
            .optional()
            .db()
    }

    /// Record one call's observation. `INSERT OR IGNORE` on the primary
    /// key makes a re-recorded result a no-op (returns false) — a
    /// worker that died after the dispatch but before the ack can safely
    /// record the same result again.
    /// Parameters are the result row's columns (task, unit, call,
    /// content, trust, time); no smaller grouping fits the callers.
    #[allow(clippy::too_many_arguments)]
    pub fn record_result(
        &self,
        task_id: &str,
        lease: &Lease,
        unit_seq: i64,
        call_id: &str,
        tool: &str,
        content: &str,
        trust: &str,
        now: &Timestamp,
    ) -> Result<bool> {
        let ts = to_rfc3339(now);
        let inserted = self.db.transaction(|c| {
            Self::guard(c, task_id, lease, &ts)?;
            let n = c
                .execute(
                    "INSERT OR IGNORE INTO task_unit_results(task_id, unit_seq, call_id, tool, content, trust, created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![task_id, unit_seq, call_id, tool, content, trust, ts],
                )
                .db()?;
            Ok(n)
        })?;
        Ok(inserted == 1)
    }

    /// Refresh a unit's recorded intent after a re-decision: the
    /// batch (same call ids) is reused, but the turn may have gained
    /// clarifications since the first decision, so the stored text
    /// and digest must move with the latest decision or resume
    /// would judge against a stale intent.
    pub fn update_intent(
        &self,
        task_id: &str,
        lease: &Lease,
        unit_seq: i64,
        intent_text: &str,
        intent_digest: &str,
        now: &Timestamp,
    ) -> Result<()> {
        let ts = to_rfc3339(now);
        self.db.transaction(|c| {
            Self::guard(c, task_id, lease, &ts)?;
            c.execute(
                "UPDATE task_units SET intent_text = ?3, intent_digest = ?4, updated_at = ?5 WHERE task_id = ?1 AND unit_seq = ?2",
                params![task_id, unit_seq, intent_text, intent_digest, ts],
            )
            .db()?;
            Ok(())
        })
    }

    /// Parameters are the unit's identity, its final status, and the
    /// turn's usage counts; see `record_result` for the same judgement.
    /// Model calls this adds to the unit come out of the ones the run
    /// reserved, so they are not counted twice.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_unit(
        &self,
        task_id: &str,
        lease: &Lease,
        unit_seq: i64,
        status: ExecStatus,
        model_calls: u64,
        tool_calls: u64,
        now: &Timestamp,
    ) -> Result<()> {
        let ts = to_rfc3339(now);
        self.db.transaction(|c| {
            Self::guard(c, task_id, lease, &ts)?;
            c.execute(
                "UPDATE task_units SET model_calls = MAX(0, model_calls - MAX(0, ?5 - (SELECT u.model_calls FROM task_units u WHERE u.task_id = ?1 AND u.unit_seq = ?2))) WHERE task_id = ?1 AND step_id = ?3 AND origin = ?4 AND EXISTS(SELECT 1 FROM task_units u WHERE u.task_id = ?1 AND u.unit_seq = ?2)",
                params![task_id, unit_seq, USAGE_STEP, run_origin(lease), model_calls as i64],
            )
            .db()?;
            c.execute(
                "UPDATE task_units SET status = ?3, model_calls = ?4, tool_calls = ?5, updated_at = ?6 WHERE task_id = ?1 AND unit_seq = ?2",
                params![task_id, unit_seq, status.as_str(), model_calls as i64, tool_calls as i64, ts],
            )
            .db()?;
            Ok(())
        })
    }

    /// The same for a unit the offline script ran: its calls are kept apart
    /// from the ones made to a model.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_simulated_unit(
        &self,
        task_id: &str,
        lease: &Lease,
        unit_seq: i64,
        status: ExecStatus,
        simulated_calls: u64,
        tool_calls: u64,
        now: &Timestamp,
    ) -> Result<()> {
        let ts = to_rfc3339(now);
        self.db.transaction(|c| {
            Self::guard(c, task_id, lease, &ts)?;
            c.execute(
                "UPDATE task_units SET status = ?3, simulated_calls = ?4, tool_calls = ?5, updated_at = ?6 WHERE task_id = ?1 AND unit_seq = ?2",
                params![task_id, unit_seq, status.as_str(), simulated_calls as i64, tool_calls as i64, ts],
            )
            .db()?;
            Ok(())
        })
    }
}
