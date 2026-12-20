//! Durable boundaries between dispatch, observation and completion.
use crate::verification::{VerificationMode, VerificationReport};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_store::{params, Connection, Db, DbResultExt, OptionalExtension};

/// A missing or damaged contract proves neither that a write may be
/// repeated nor that a previous result can cover the current step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ActionMatch {
    Same,
    Different,
    Unknown,
}

pub(crate) fn match_blocker(db: &Db, operation: &str, step: &crate::plan::PlanStep) -> Result<ActionMatch> {
    let conn = db.conn();
    let mut query = conn.prepare(
        "SELECT contract FROM verification_runs WHERE version=0 AND step_id=?1",
    ).db()?;
    let mut rows = query.query(params![operation]).db()?;
    let Some(row) = rows.next().db()? else {
        return Ok(ActionMatch::Unknown);
    };
    let raw: String = row.get(0).db()?;
    if rows.next().db()?.is_some() {
        return Ok(ActionMatch::Unknown);
    }
    let Ok(contract) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(ActionMatch::Unknown);
    };
    let (Some(tool), Some(args)) = (contract["tool"].as_str(), contract.get("arguments")) else {
        return Ok(ActionMatch::Unknown);
    };
    use hatch_tools::operation::plain_arguments;
    Ok(if tool == step.tool && plain_arguments(args) == plain_arguments(&step.arguments) {
        ActionMatch::Same
    } else {
        ActionMatch::Different
    })
}

#[derive(Clone, Debug)]
pub struct ExecutionRecord {
    pub contract: String,
    pub mode: VerificationMode,
    pub phase: String,
    pub output: String,
    pub receipt: String,
    pub approval_id: String,
    pub attempts: u32,
}
/// A direct action recorded before it ran whose outcome is not settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenIntent {
    pub owner: String,
    pub key: String,
    /// The frozen contract: `{"tool","arguments","rules"}`.
    pub contract: String,
    pub recorded_at: String,
    /// `dispatching` (running, or its process was lost), `unknown` (ended
    /// with an unknown outcome), or `executed` (reconciled as applied,
    /// not yet verified). A record of an action already carried out
    /// ([`DirectBegin::Done`]) is `executed` or `verified`.
    pub phase: String,
}

/// Whether a direct action could be recorded to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectBegin {
    /// Recorded as running.
    Started,
    /// The same action is still held; nothing was recorded.
    Held(OpenIntent),
    /// The same action was already carried out by the same operation (see
    /// [`Replay`]); nothing was recorded. `phase` is `executed` or
    /// `verified`.
    Done(OpenIntent),
}

/// What tells a direct action already carried out apart from a new one
/// (see [`VerificationStore::begin_direct_for`]).
pub struct Replay<'a> {
    /// The origin the new action runs under. A record of the same action
    /// from another run of a recurring origin (another run of a scheduled
    /// job, see [`hatch_core::ids::same_run`]) is another operation. A
    /// record that kept no origin ran under its conversation's own
    /// (`owner`).
    pub origin: &'a str,
    /// Whether an earlier record of the same action under the same origin
    /// is nevertheless a different operation, as two distinct plan steps
    /// that authorize the same action are. Anything this cannot show is
    /// the same operation.
    pub independent: &'a dyn Fn(&OpenIntent) -> Result<bool>,
}

/// The key the origin of a direct action is kept under in its contract.
pub const CONTRACT_ORIGIN: &str = "origin";

/// The receipt of a direct action the user reconciled as applied: it took
/// effect by their account, with no execution receipt of its own.
pub const RECONCILED_APPLIED: &str = "reconciled:applied";

fn open_intent(r: &hatch_store::rusqlite::Row<'_>) -> hatch_store::rusqlite::Result<OpenIntent> {
    Ok(OpenIntent {
        owner: r.get(0)?,
        key: r.get(1)?,
        contract: r.get(2)?,
        recorded_at: r.get(3)?,
        phase: r.get(4)?,
    })
}

/// One execution receipt to persist before verification reads it back.
pub struct Executed<'a> {
    pub owner: &'a str,
    pub version: i64,
    pub step: &'a str,
    pub output: &'a str,
    pub receipt: &'a str,
    pub approval: &'a str,
    pub now: &'a Timestamp,
}

pub struct VerificationStore<'a> {
    db: &'a Db,
    fence: Option<LeaseFence>,
}

/// The task lease a verification writer claims to hold. When set, every
/// guarded write also requires the owning task to still be running
/// under exactly this lease (owner + generation), so a worker that
/// lost its lease cannot land late verification writes inside the same
/// plan version.
#[derive(Clone, Debug)]
pub struct LeaseFence {
    pub owner: String,
    pub generation: i64,
}

impl<'a> VerificationStore<'a> {
    pub fn new(db: &'a Db) -> Self {
        Self { db, fence: None }
    }

    pub fn with_fence(db: &'a Db, fence: Option<LeaseFence>) -> Self {
        Self { db, fence }
    }

    pub fn get(&self, owner: &str, version: i64, step: &str) -> Result<Option<ExecutionRecord>> {
        let row: Option<(String,String,String,String,String,String,u32)> = self.db.conn().query_row(
            "SELECT contract,mode,phase,output,receipt,approval_id,attempts FROM verification_runs WHERE owner=?1 AND version=?2 AND step_id=?3",
            params![owner,version,step], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)))
            .optional().db()?;
        row.map(
            |(contract, mode, phase, output, receipt, approval_id, attempts)| {
                let mode = match mode.as_str() {
                    "off" => VerificationMode::Off,
                    "observe" => VerificationMode::Observe,
                    "enforce" => VerificationMode::Enforce,
                    _ => return Err(Error::Storage("无效的持久验证模式".into())),
                };
                Ok(ExecutionRecord {
                    contract,
                    mode,
                    phase,
                    output,
                    receipt,
                    approval_id,
                    attempts,
                })
            },
        )
        .transpose()
    }

    /// Frozen once per execution version. Returns false if another runner owns it.
    pub fn begin(
        &self,
        owner: &str,
        version: i64,
        step: &str,
        contract: &str,
        mode: VerificationMode,
        now: &Timestamp,
    ) -> Result<bool> {
        self.db.transaction(|c| {
            guard(c, owner, version, self.fence.as_ref())?;
            if !owner.starts_with("chat:") {
                let plan = crate::PlanStore::new(self.db).get(owner)?.ok_or_else(|| Error::NotFound(owner.into()))?;
                let frozen: serde_json::Value = serde_json::from_str(contract)?;
                if frozen.get("goal").and_then(serde_json::Value::as_str) != Some(plan.goal.as_str()) {
                    return Err(Error::Invalid("执行前目标已变化，拒绝旧契约".into()));
                }
                if step != "@task-completion" {
                    let current = plan.steps.iter().find(|s| s.id == step).ok_or_else(|| Error::NotFound(step.into()))?;
                    if crate::verification::contract(&plan,current)? != contract {
                        return Err(Error::Invalid("执行前步骤验收契约已变化".into()));
                    }
                }
            }
            Ok(c.execute("INSERT OR IGNORE INTO verification_runs(owner,version,step_id,contract,mode,phase,updated_at) VALUES(?1,?2,?3,?4,?5,'dispatching',?6)",
                params![owner,version,step,contract,mode.as_str(),to_rfc3339(now)]).db()? == 1)
        })
    }

    /// Keep the original execution output even if later verification fails.
    pub fn executed(&self, e: &Executed) -> Result<()> {
        self.db.transaction(|c| {
            guard(c, e.owner, e.version, self.fence.as_ref())?;
            let n = c.execute("UPDATE verification_runs SET phase='executed',output=?4,receipt=?5,approval_id=?6,updated_at=?7 WHERE owner=?1 AND version=?2 AND step_id=?3 AND phase IN ('dispatching','waiting')",
                params![e.owner, e.version, e.step, e.output, e.receipt, e.approval, to_rfc3339(e.now)]).db()?;
            if n != 1 { return Err(Error::Invalid("执行回执已保存或执行版本已失效".into())); }
            Ok(())
        })
    }

    pub fn waiting(
        &self,
        owner: &str,
        version: i64,
        step: &str,
        approval: &str,
        now: &Timestamp,
    ) -> Result<()> {
        self.db.transaction(|c| {
            guard(c, owner, version, self.fence.as_ref())?;
            c.execute("UPDATE verification_runs SET phase='waiting',approval_id=?4,updated_at=?5 WHERE owner=?1 AND version=?2 AND step_id=?3 AND phase='dispatching'",
                params![owner,version,step,approval,to_rfc3339(now)]).db()?;
            Ok(())
        })
    }

    /// A positively rejected dispatch can be retried; executed receipts are never removed.
    pub fn rejected(&self, owner: &str, version: i64, step: &str) -> Result<()> {
        self.db.conn().execute("DELETE FROM verification_runs WHERE owner=?1 AND version=?2 AND step_id=?3 AND phase='dispatching'",
            params![owner,version,step]).db()?;
        Ok(())
    }

    /// A user reconciled a plan step's attempt as not applied: its
    /// dispatch record (running, or waiting on an approval) is cleared so
    /// the plan may carry the step out again. Executed receipts are kept.
    pub fn reopen(&self, owner: &str, version: i64, step: &str) -> Result<()> {
        self.db.conn().execute("DELETE FROM verification_runs WHERE owner=?1 AND version=?2 AND step_id=?3 AND phase IN ('dispatching','waiting')",
            params![owner,version,step]).db()?;
        Ok(())
    }

    /// A plan step's attempt through `approval_id` was reconciled as not
    /// applied: the dispatch record waiting on that approval is cleared.
    pub fn reopen_for_approval(&self, approval_id: &str) -> Result<()> {
        if approval_id.is_empty() {
            return Ok(());
        }
        self.db.conn().execute("DELETE FROM verification_runs WHERE approval_id=?1 AND version>0 AND phase IN ('dispatching','waiting')",
            params![approval_id]).db()?;
        Ok(())
    }

    pub fn save(&self, report: &VerificationReport) -> Result<()> {
        self.db.transaction(|c| {
            guard(c, &report.owner, report.version, self.fence.as_ref())?;
            let frozen: (String,String) = c.query_row("SELECT contract,mode FROM verification_runs WHERE owner=?1 AND version=?2 AND step_id=?3",
                params![report.owner,report.version,report.step_id], |r| Ok((r.get(0)?,r.get(1)?))).db()?;
            if crate::verification::digest(frozen.0.as_bytes()) != report.contract_digest
                || frozen.1 != report.mode.as_str()
                || crate::verification::digest(crate::verification::RULESET.as_bytes()) != report.rules_digest
                || report.attempt == 0 || report.attempt > crate::verification::MAX_OBSERVATIONS {
                return Err(Error::Invalid("验证报告不匹配固定契约、模式、规则版本或预算".into()));
            }
            let n = c.execute("UPDATE verification_runs SET attempts=?4,phase='verified',updated_at=?5 WHERE owner=?1 AND version=?2 AND step_id=?3 AND attempts=?6 AND phase IN ('executed','verified')",
                params![report.owner,report.version,report.step_id,report.attempt,report.observed_at,report.attempt.saturating_sub(1)]).db()?;
            if n != 1 { return Err(Error::Invalid("验证轮次已变化，拒绝迟到的验证报告".into())); }
            c.execute("INSERT INTO verification_reports(owner,version,step_id,attempt,report_json,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
                params![report.owner,report.version,report.step_id,report.attempt,serde_json::to_string(report)?,report.observed_at]).db()?;
            Ok(())
        })
    }

    pub fn reports(&self, owner: &str) -> Result<Vec<VerificationReport>> {
        let c = self.db.conn();
        let mut q = c
            .prepare("SELECT report_json FROM verification_reports WHERE owner=?1 ORDER BY id")
            .db()?;
        let rows = q
            .query_map(params![owner], |r| r.get::<_, String>(0))
            .db()?;
        let json = rows
            .collect::<hatch_store::rusqlite::Result<Vec<_>>>()
            .db()?;
        json.into_iter()
            .map(|s| serde_json::from_str(&s).map_err(Into::into))
            .collect()
    }

    pub fn records(&self, owner: &str) -> Result<Vec<(String, i64, ExecutionRecord)>> {
        let c = self.db.conn();
        let mut q = c
            .prepare("SELECT step_id,version FROM verification_runs WHERE owner=?1 ORDER BY rowid")
            .db()?;
        let keys = q
            .query_map(params![owner], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .db()?
            .collect::<hatch_store::rusqlite::Result<Vec<_>>>()
            .db()?;
        keys.into_iter()
            .map(|(id, v)| Ok((id.clone(), v, self.get(owner, v, &id)?.unwrap())))
            .collect()
    }

    /// Direct actions whose outcome nobody knows yet: still running
    /// (`dispatching`), or ended with an unknown outcome (`unknown`).
    /// `owner` narrows the list to one conversation. Oldest first.
    pub fn open_direct(&self, owner: Option<&str>) -> Result<Vec<OpenIntent>> {
        let c = self.db.conn();
        let mut q = c
            .prepare(
                "SELECT owner,step_id,contract,updated_at,phase FROM verification_runs \
                 WHERE version=0 AND phase IN ('dispatching','unknown') AND step_id LIKE 'direct:%' \
                 AND (?1 IS NULL OR owner=?1) ORDER BY rowid",
            )
            .db()?;
        let rows = q
            .query_map(params![owner], open_intent)
            .db()?;
        rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>().db()
    }

    /// Record a direct action right before it runs, unless the same action
    /// (`tool` with exactly these `arguments`) in this conversation is
    /// still held: running, ended with an unknown outcome, or reconciled
    /// by the user as applied and not yet verified. Running it again could
    /// apply it twice. The check and the record are one transaction, so
    /// two runners cannot both pass the check. An action carried out
    /// before never holds it here (see [`Self::begin_direct_for`]).
    #[allow(clippy::too_many_arguments)]
    pub fn begin_direct(
        &self,
        owner: &str,
        key: &str,
        tool: &str,
        arguments: &serde_json::Value,
        contract: &str,
        mode: VerificationMode,
        now: &Timestamp,
    ) -> Result<DirectBegin> {
        self.begin_direct_for(owner, key, tool, arguments, contract, mode, now, None)
    }

    /// [`Self::begin_direct`] that, with `replay`, also refuses the same
    /// action already carried out in this conversation (executed, or
    /// verified) by the same operation: a later turn, or a plan bound to
    /// the conversation later, must not apply a write that already took
    /// effect a second time. Only the same run counts, and `replay` may
    /// show the earlier one was another operation (see [`Replay`]).
    #[allow(clippy::too_many_arguments)]
    pub fn begin_direct_for(
        &self,
        owner: &str,
        key: &str,
        tool: &str,
        arguments: &serde_json::Value,
        contract: &str,
        mode: VerificationMode,
        now: &Timestamp,
        replay: Option<&Replay<'_>>,
    ) -> Result<DirectBegin> {
        self.db.transaction(|c| {
            let mut q = c
                .prepare(
                    "SELECT owner,step_id,contract,updated_at,phase,receipt FROM verification_runs \
                     WHERE owner=?1 AND version=0 AND step_id LIKE 'direct:%' \
                     AND phase IN ('dispatching','unknown','executed','verified') ORDER BY rowid",
                )
                .db()?;
            let records = q
                .query_map(params![owner], |r| Ok((open_intent(r)?, r.get::<_, String>(5)?)))
                .db()?
                .collect::<hatch_store::rusqlite::Result<Vec<_>>>()
                .db()?;
            // The record's frozen contract, when it is the same action. A
            // record frozen before the operation marker was taken off
            // calls may still carry it: it is read without it, as the
            // action it named, so a stored marker never makes the same
            // action look new.
            let same = |h: &OpenIntent| -> Option<serde_json::Value> {
                let frozen = serde_json::from_str::<serde_json::Value>(&h.contract).ok()?;
                let stored = frozen
                    .get("arguments")
                    .map(hatch_tools::operation::plain_arguments)?;
                (frozen.get("tool").and_then(|t| t.as_str()) == Some(tool)
                    && stored == hatch_tools::operation::plain_arguments(arguments))
                .then_some(frozen)
            };
            for (h, receipt) in &records {
                let held = matches!(h.phase.as_str(), "dispatching" | "unknown")
                    || (h.phase == "executed" && receipt == RECONCILED_APPLIED);
                if held && same(h).is_some() {
                    return Ok(DirectBegin::Held(h.clone()));
                }
            }
            if let Some(replay) = replay {
                for (h, _) in &records {
                    if !matches!(h.phase.as_str(), "executed" | "verified") {
                        continue;
                    }
                    let Some(frozen) = same(h) else { continue };
                    let origin = frozen
                        .get(CONTRACT_ORIGIN)
                        .and_then(|o| o.as_str())
                        .unwrap_or(owner);
                    if hatch_core::ids::same_run(origin, replay.origin)
                        && !(replay.independent)(h)?
                    {
                        return Ok(DirectBegin::Done(h.clone()));
                    }
                }
            }
            c.execute(
                "INSERT INTO verification_runs(owner,version,step_id,contract,mode,phase,updated_at) \
                 VALUES(?1,0,?2,?3,?4,'dispatching',?5)",
                params![owner, key, contract, mode.as_str(), to_rfc3339(now)],
            )
            .db()?;
            Ok(DirectBegin::Started)
        })
    }

    /// A running direct action ended and nobody can tell whether it took
    /// effect: it waits for reconciliation.
    ///
    /// The record must still be running: settling one that is not (it
    /// was settled meanwhile, or never begun) is an error, so a caller
    /// settling it together with the step it holds writes neither.
    pub fn outcome_unknown(&self, owner: &str, key: &str, now: &Timestamp) -> Result<()> {
        let n = self
            .db
            .conn()
            .execute(
                "UPDATE verification_runs SET phase='unknown',updated_at=?3 \
                 WHERE owner=?1 AND version=0 AND step_id=?2 AND phase='dispatching'",
                params![owner, key, to_rfc3339(now)],
            )
            .db()?;
        if n != 1 {
            return Err(Error::Invalid(format!(
                "direct action {key} is no longer recorded as running; its outcome was not recorded"
            )));
        }
        Ok(())
    }

    /// The user says a direct action recorded as running is not running
    /// any more (its process is gone): its outcome is unknown. A running
    /// action is never released or reconciled directly, since its real
    /// receipt may still arrive. Returns false if it is not running.
    pub fn interrupted(&self, owner: &str, key: &str, now: &Timestamp) -> Result<bool> {
        let n = self
            .db
            .conn()
            .execute(
                "UPDATE verification_runs SET phase='unknown',updated_at=?3 \
                 WHERE owner=?1 AND version=0 AND step_id=?2 AND phase='dispatching'",
                params![owner, key, to_rfc3339(now)],
            )
            .db()?;
        Ok(n == 1)
    }

    /// The user's account of a direct action whose outcome was unknown.
    /// `applied` keeps it, under its own identity, as an executed action
    /// still to be verified (with `note` as its output); until verified,
    /// the same action is not run again. Otherwise nothing took effect and
    /// the record is released, so the same action may run again. Only an
    /// action that ended unknown can be reconciled, never one still
    /// running. Returns false if there is no such action.
    pub fn settle_open(
        &self,
        owner: &str,
        key: &str,
        applied: bool,
        note: &str,
        now: &Timestamp,
    ) -> Result<bool> {
        let c = self.db.conn();
        let n = if applied {
            c.execute(
                "UPDATE verification_runs SET phase='executed',output=?3,receipt=?4,updated_at=?5 \
                 WHERE owner=?1 AND version=0 AND step_id=?2 AND phase='unknown'",
                params![owner, key, note, RECONCILED_APPLIED, to_rfc3339(now)],
            )
        } else {
            c.execute(
                "DELETE FROM verification_runs \
                 WHERE owner=?1 AND version=0 AND step_id=?2 AND phase='unknown'",
                params![owner, key],
            )
        }
        .db()?;
        Ok(n == 1)
    }

    pub fn latest(
        &self,
        owner: &str,
        version: i64,
        step: &str,
    ) -> Result<Option<VerificationReport>> {
        let json: Option<String> = self.db.conn().query_row(
            "SELECT report_json FROM verification_reports WHERE owner=?1 AND version=?2 AND step_id=?3 ORDER BY attempt DESC LIMIT 1",
            params![owner,version,step], |r| r.get(0)).optional().db()?;
        json.map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }
}

/// All writes and completion commits check the plan version in the same transaction.
/// With a lease fence, the owning task must also still be running under
/// that exact lease, fencing out a stale worker's late writes.
pub(crate) fn guard(
    c: &Connection,
    owner: &str,
    version: i64,
    fence: Option<&LeaseFence>,
) -> Result<()> {
    if owner.starts_with("chat:") {
        return Ok(());
    }
    if let Some(f) = fence {
        let held: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE plan_id=?1 AND status='running' AND lease_owner=?2 AND lease_generation=?3)",
            params![owner, f.owner, f.generation],
            |r| r.get(0),
        ).db()?;
        if !held {
            return Err(Error::Invalid(
                "任务租约已失效或已被他人接管，拒绝提交验证结果".into(),
            ));
        }
    }
    let stopped: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM tasks WHERE plan_id=?1 AND status IN ('cancelled','paused'))",
        params![owner],|r| r.get(0)).db()?;
    if stopped {
        return Err(Error::Invalid("任务已取消或暂停，拒绝提交验证结果".into()));
    }
    let state: Option<(i64, String)> = c
        .query_row(
            "SELECT version,status FROM plans WHERE id=?1",
            params![owner],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .db()?;
    match state {
        Some((v, s)) if v == version && matches!(s.as_str(), "approved" | "executing") => Ok(()),
        _ => Err(Error::Invalid("验证目标的计划版本或状态已失效".into())),
    }
}

#[cfg(test)]
#[path = "../tests/unit/verification_store_fence_tests.rs"]
mod fence_tests;

#[cfg(test)]
#[path = "../tests/unit/direct_replay.rs"]
mod direct_replay_tests;
