//! Pause / resume / fail transitions on [`PlanStore`].
//!
//! Kept separate from [`crate::transitions`] so each file stays small.
//! These are the P1 D1 additions to the state machine:
//!
//! * `blocked` — an executing plan paused while it waits on something
//!   external (an approval, the user, an external dependency). It resumes
//!   to `executing` when that arrives. It is NOT terminal, and it is NOT
//!   `needs_reapproval`: that state means the content changed and a fresh
//!   approval round is required. The resume paths differ, so the states
//!   stay apart.
//! * `failed` — the terminal state for a run that died irrecoverably.
//!   Distinct from a single failed step (`StepStatus::Failed`).
//! * `current_step` — the id of the step execution has reached. Step ids
//!   (not indices): an index goes stale the moment a step is inserted or
//!   removed before it, while an id either still exists or is detectably
//!   dangling — the runner falls back to the first unfinished step then.

use crate::plan::{Plan, PlanStatus};
use crate::store::PlanStore;
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_store::{params, DbResultExt};

impl<'a> PlanStore<'a> {
    /// Pause an executing plan while it waits on something external.
    /// Only `executing` can block — a plan that never started has
    /// nothing to pause. The reason is recorded as the decision note
    /// (same pattern as reject / cancel), so `show` names why it waits.
    /// `current_step` is kept: the run resumes at the same step.
    pub fn block(
        &self,
        id: &str,
        decided_by: &str,
        reason: &str,
        now: &Timestamp,
    ) -> Result<Plan> {
        let plan = self
            .get(id)?
            .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))?;
        if plan.status != PlanStatus::Executing {
            return Err(Error::Invalid(format!(
                "plan {} 处于 {}，不能暂停（只能暂停执行中的计划）",
                id,
                plan.status.as_str()
            )));
        }
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = 'blocked', decided_at = ?2, decided_by = ?3, decision_note = ?4, updated_at = ?5 WHERE id = ?1",
                params![id, to_rfc3339(now), decided_by, reason, to_rfc3339(now)],
            )
            .db()?;
        self.db.audit(
            &format!("plan:{id}"),
            "plan_blocked",
            &format!("暂停计划（{decided_by}）：{reason}"),
        )?;
        Ok(self.get(id)?.unwrap())
    }

    /// Resume a blocked plan. It returns to `executing` — the thing it
    /// waited on has arrived, so no fresh approval round is needed.
    /// The decision note is left as the history of why it blocked.
    pub fn unblock(&self, id: &str, now: &Timestamp) -> Result<Plan> {
        let plan = self
            .get(id)?
            .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))?;
        if plan.status != PlanStatus::Blocked {
            return Err(Error::Invalid(format!(
                "plan {} 处于 {}，没有在暂停，不能恢复",
                id,
                plan.status.as_str()
            )));
        }
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = 'executing', updated_at = ?2 WHERE id = ?1",
                params![id, to_rfc3339(now)],
            )
            .db()?;
        self.db
            .audit(&format!("plan:{id}"), "plan_unblocked", "暂停结束，恢复执行")?;
        Ok(self.get(id)?.unwrap())
    }

    /// Fail a plan irrecoverably. Only `executing` and `blocked` can
    /// fail — both are in-flight; a plan that never started cannot fail,
    /// and a terminal plan cannot fail twice. `current_step` is kept: it
    /// names the step where the run died.
    pub fn fail(
        &self,
        id: &str,
        decided_by: &str,
        reason: &str,
        now: &Timestamp,
    ) -> Result<Plan> {
        let plan = self
            .get(id)?
            .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))?;
        if !matches!(plan.status, PlanStatus::Executing | PlanStatus::Blocked) {
            return Err(Error::Invalid(format!(
                "plan {} 处于 {}，不能标记失败（只能让执行中或暂停中的计划失败）",
                id,
                plan.status.as_str()
            )));
        }
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = 'failed', decided_at = ?2, decided_by = ?3, decision_note = ?4, updated_at = ?5 WHERE id = ?1",
                params![id, to_rfc3339(now), decided_by, reason, to_rfc3339(now)],
            )
            .db()?;
        self.db.audit(
            &format!("plan:{id}"),
            "plan_failed",
            &format!("计划失败（{decided_by}）：{reason}"),
        )?;
        Ok(self.get(id)?.unwrap())
    }

    /// Point the plan at the step execution has reached (`None` clears
    /// it — a finished plan has no current step). The id must be a step
    /// of this plan; an unknown id is an error, never a silent dangle.
    pub fn set_current_step(
        &self,
        id: &str,
        step_id: Option<&str>,
        now: &Timestamp,
    ) -> Result<Plan> {
        let plan = self
            .get(id)?
            .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))?;
        if let Some(sid) = step_id {
            if !plan.steps.iter().any(|s| s.id == sid) {
                return Err(Error::NotFound(format!("plan {id} 中没有步骤 {sid}")));
            }
        }
        self.db
            .conn()
            .execute(
                "UPDATE plans SET current_step = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, step_id.unwrap_or(""), to_rfc3339(now)],
            )
            .db()?;
        Ok(self.get(id)?.unwrap())
    }
}

#[cfg(test)]
#[path = "../tests/unit/blocking.rs"]
mod tests;
