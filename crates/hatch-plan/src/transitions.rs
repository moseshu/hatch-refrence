//! State transitions on [`PlanStore`].
//!
//! Kept separate from [`crate::store`] so each file stays small. These are
//! the methods that change a plan's status: approve / reject / cancel /
//! edit (which re-requires approval) / deviation flagging / run bookkeeping.
//!
//! Every change to what a plan authorizes commits a new version through
//! [`PlanStore::bump_version_changing`], which moves the plan's step
//! operations to it in the same transaction: an edit, a local replan and
//! a task command all go through it, so no entry point can change a plan
//! without voiding what the old version authorized.

use crate::failure::FailureKind;
use crate::plan::{Plan, PlanStatus, StepEdit, StepStatus};
use crate::store::PlanStore;
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_policy::{plan_scope, ApprovalStatus, ClaimStatus, StepClaims};
use hatch_store::{params, DbResultExt};

impl<'a> PlanStore<'a> {
    fn set_status(&self, id: &str, status: PlanStatus, now: &Timestamp) -> Result<()> {
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, status.as_str(), to_rfc3339(now)],
            )
            .db()?;
        Ok(())
    }

    /// Approve a plan: only from `pending_approval` or `needs_reapproval`.
    /// Snapshots the exact steps approved and records who decided and when.
    /// The approval queue is the source of truth — a `plan_approve` entry
    /// for exactly this plan version must already be decided `Approved`
    /// (see [`crate::approval`]); without it this refuses. The approval is
    /// a distinct, auditable decision — it is also written to the audit log.
    pub fn approve(&self, id: &str, decided_by: &str, note: &str, now: &Timestamp) -> Result<Plan> {
        let plan = self
            .get(id)?
            .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))?;
        if !matches!(
            plan.status,
            PlanStatus::PendingApproval | PlanStatus::NeedsReapproval
        ) {
            return Err(Error::Invalid(format!(
                "plan {} 处于 {}，不能批准（只能批准待审批或需重新审批的计划）",
                id,
                plan.status.as_str()
            )));
        }
        // The approval queue is the single source of truth: the newest
        // entry for exactly this plan version must be decided `Approved`.
        // A direct call without a decided entry fails — a plan cannot be
        // approved by flipping the plan table alone.
        let entry = crate::approval::latest_plan_approval(self.db, &plan)?.ok_or_else(|| {
            Error::Invalid(format!(
                "plan {id} 没有审批队列记录，不能批准；请先提交审批"
            ))
        })?;
        match entry.status {
            // Executed means the decision was Approved and the executor
            // already applied it (the plan-status check above normally
            // rejects this call first — this arm only keeps the match
            // honest about what "decided Approved" covers).
            ApprovalStatus::Approved | ApprovalStatus::Executed => {}
            ApprovalStatus::Pending => {
                return Err(Error::Invalid(format!(
                    "plan {id} 的审批 {} 尚未通过，不能批准",
                    entry.id
                )))
            }
            ApprovalStatus::Invalidated => {
                return Err(Error::Invalid(format!(
                    "plan {id} 的审批 {} 已随计划版本失效；请重新提交审批",
                    entry.id
                )))
            }
            ApprovalStatus::NeedsReview => {
                return Err(Error::Invalid(format!(
                    "plan {id} 的审批 {} 执行结果不明，需人工核对供应商后再重新提交审批",
                    entry.id
                )))
            }
            ApprovalStatus::Rejected | ApprovalStatus::Expired | ApprovalStatus::Failed => {
                return Err(Error::Invalid(format!(
                    "plan {id} 的审批 {} 已{}，批准失效；请重新提交审批",
                    entry.id,
                    match entry.status {
                        ApprovalStatus::Rejected => "拒绝",
                        ApprovalStatus::Expired => "过期",
                        _ => "执行失败",
                    }
                )))
            }
        }
        let snapshot = Plan::steps_json(&plan.steps);
        let hash = Plan::steps_hash(&plan.steps);
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = 'approved', decided_at = ?2, decided_by = ?3, decision_note = ?4, approved_steps_json = ?5, approved_hash = ?6, deviation = '', updated_at = ?7 WHERE id = ?1",
                params![id, to_rfc3339(now), decided_by, note, snapshot, hash, to_rfc3339(now)],
            )
            .db()?;
        self.db.audit(
            &format!("plan:{id}"),
            "plan_approved",
            &format!("批准计划（{decided_by}）：{}", plan.task),
        )?;
        Ok(self.get(id)?.unwrap())
    }

    /// §10.2: commit a new plan version that changes no step's
    /// definition (see [`bump_version_changing`](Self::bump_version_changing)).
    pub fn bump_version(&self, id: &str, expected: u64, now: &Timestamp) -> Result<Plan> {
        self.bump_version_changing(id, expected, &[], now)
    }

    /// §10.2: commit a new plan version, but only when the caller
    /// expected the current one — one conditional UPDATE, so two
    /// commands racing on the same expected version cannot both win.
    ///
    /// Every plan change that affects what may run goes through here, so
    /// the authorization version and the operations it covers move
    /// together, in one transaction
    /// ([`StepClaims::advance`](hatch_policy::StepClaims::advance)):
    /// approvals still waiting under the old version are voided (and a
    /// plan step waiting on one goes back to pending, to be proposed
    /// again under the new version); a step not in `changed` keeps its
    /// operation — done, running or unknown — under its own identity, so
    /// it is never carried out again because of the new version; a step
    /// in `changed` is carried out afresh, and is refused while its old
    /// effect is running or unknown. The caller changes the steps and
    /// records the command.
    pub fn bump_version_changing(
        &self,
        id: &str,
        expected: u64,
        changed: &[String],
        now: &Timestamp,
    ) -> Result<Plan> {
        self.db.transaction(|_| {
            let plan = self
                .get(id)?
                .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))?;
            if plan.status.is_terminal() {
                return Err(Error::Conflict(format!(
                    "plan {} 处于 {}，不能变更版本",
                    id,
                    plan.status.as_str()
                )));
            }
            let bumped = self
                .db
                .conn()
                .execute(
                    "UPDATE plans SET version = version + 1, updated_at = ?2 WHERE id = ?1 AND version = ?3",
                    params![id, to_rfc3339(now), expected as i64],
                )
                .db()?;
            if bumped == 0 {
                return Err(Error::Conflict(format!(
                    "plan {} 的版本已是 v{}，不是期望的 v{}（版本已推进，指令过期）",
                    id, plan.version, expected
                )));
            }
            let to = expected + 1;
            let advanced = StepClaims::new(self.db).advance(
                &plan_scope(id),
                expected as i64,
                to as i64,
                changed,
                now,
            )?;
            for approval in &advanced.voided {
                self.release_approval(approval, now)?;
            }
            if !advanced.carried.is_empty() || !advanced.voided.is_empty() {
                self.db.audit(
                    &format!("plan:{id}"),
                    "plan_version_advanced",
                    &format!(
                        "计划 v{expected} → v{to}：沿用步骤 {}（原执行身份与回执不变）；失效审批 {}",
                        if advanced.carried.is_empty() { "无".to_string() } else { advanced.carried.join("、") },
                        if advanced.voided.is_empty() { "无".to_string() } else { advanced.voided.join("、") },
                    ),
                )?;
            }
            self.get(id)?
                .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))
        })
    }

    /// Reject a plan (from draft / pending / needs-reapproval / approved).
    pub fn reject(&self, id: &str, decided_by: &str, note: &str, now: &Timestamp) -> Result<Plan> {
        let plan = self
            .get(id)?
            .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))?;
        if !matches!(
            plan.status,
            PlanStatus::Draft
                | PlanStatus::PendingApproval
                | PlanStatus::NeedsReapproval
                | PlanStatus::Approved
        ) {
            return Err(Error::Invalid(format!(
                "plan {} 处于 {}，不能拒绝",
                id,
                plan.status.as_str()
            )));
        }
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = 'rejected', decided_at = ?2, decided_by = ?3, decision_note = ?4, updated_at = ?5 WHERE id = ?1",
                params![id, to_rfc3339(now), decided_by, note, to_rfc3339(now)],
            )
            .db()?;
        self.db.audit(
            &format!("plan:{id}"),
            "plan_rejected",
            &format!("拒绝计划（{decided_by}）：{}", plan.task),
        )?;
        Ok(self.get(id)?.unwrap())
    }

    /// Cancel a plan (from draft / pending / approved / needs-reapproval /
    /// executing). A cancelled plan never runs.
    pub fn cancel(&self, id: &str, decided_by: &str, note: &str, now: &Timestamp) -> Result<Plan> {
        let plan = self
            .get(id)?
            .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))?;
        if plan.status.is_terminal() {
            return Err(Error::Invalid(format!(
                "plan {} 已是终态 {}，不能取消",
                id,
                plan.status.as_str()
            )));
        }
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = 'cancelled', decided_at = ?2, decided_by = ?3, decision_note = ?4, updated_at = ?5 WHERE id = ?1",
                params![id, to_rfc3339(now), decided_by, note, to_rfc3339(now)],
            )
            .db()?;
        self.db.audit(
            &format!("plan:{id}"),
            "plan_cancelled",
            &format!("取消计划（{decided_by}）：{}", plan.task),
        )?;
        Ok(self.get(id)?.unwrap())
    }

    /// Edit one step (see [`edit_step_at`](Self::edit_step_at)), at
    /// whatever version the plan is now.
    pub fn edit_step(
        &self,
        id: &str,
        step_id: &str,
        edit: StepEdit,
        now: &Timestamp,
    ) -> Result<Plan> {
        self.edit_step_at(id, step_id, edit, None, now)
    }

    /// Edit one step, in one transaction. The edit commits a new plan
    /// version ([`bump_version_changing`](Self::bump_version_changing),
    /// conditional on `expected` when given, else on the version read):
    /// nothing proposed or approved under the old version can run under
    /// the new one, and the other steps keep their operations. The edited
    /// step starts over — its status, output and approval reference are
    /// cleared, so no earlier receipt is ever read as the new definition's
    /// — and an edit is refused while its old effect is running or
    /// unknown, or after it took effect (redoing a done step is a replan).
    /// An approved / needs-reapproval plan drops back to
    /// `pending_approval` and its approved snapshot is cleared — editing
    /// always re-requires approval. A draft stays a draft.
    pub fn edit_step_at(
        &self,
        id: &str,
        step_id: &str,
        edit: StepEdit,
        expected: Option<u64>,
        now: &Timestamp,
    ) -> Result<Plan> {
        self.db.transaction(|_| self.edit_step_in(id, step_id, edit, expected, now))
    }

    fn edit_step_in(
        &self,
        id: &str,
        step_id: &str,
        edit: StepEdit,
        expected: Option<u64>,
        now: &Timestamp,
    ) -> Result<Plan> {
        let plan = self
            .get(id)?
            .ok_or_else(|| Error::NotFound(format!("plan {id} 不存在")))?;
        if let Some(v) = expected.filter(|v| *v != plan.version) {
            return Err(Error::Conflict(format!(
                "plan {} 的版本已是 v{}，不是期望的 v{}（版本已推进，指令过期）",
                id, plan.version, v
            )));
        }
        if matches!(plan.status, PlanStatus::Executing | PlanStatus::Completed) {
            return Err(Error::Conflict(format!(
                "plan {} 处于 {}，不能编辑（先取消）",
                id,
                plan.status.as_str()
            )));
        }
        if plan.status.is_terminal() {
            return Err(Error::Conflict(format!(
                "plan {} 已是终态 {}，不能编辑",
                id,
                plan.status.as_str()
            )));
        }
        let idx = plan
            .steps
            .iter()
            .position(|s| s.id == step_id)
            .ok_or_else(|| Error::NotFound(format!("plan {id} 中没有步骤 {step_id}")))?;
        // A step that already took effect is not rewritten: the receipt
        // answers for the definition that ran. Redoing it is a replan.
        let took_effect = plan.steps[idx].status == StepStatus::Done
            || StepClaims::new(self.db)
                .effective_step(&plan_scope(id), plan.version as i64, step_id)?
                .is_some_and(|c| c.status == ClaimStatus::Done);
        if took_effect {
            return Err(Error::Conflict(format!(
                "步骤 {step_id} 已执行完成，不能编辑；如需按新内容重做，请重规划该步骤"
            )));
        }
        // The new version: the other steps keep their operations; this
        // one is refused while its old effect is running or unknown.
        self.bump_version_changing(id, plan.version, &[step_id.to_string()], now)?;
        let mut step = plan.steps[idx].clone();
        if let Some(t) = edit.tool {
            step.tool = t;
        }
        if let Some(a) = edit.arguments {
            step.arguments = a;
        }
        if let Some(f) = edit.files {
            step.files = f;
        }
        if let Some(t) = edit.title {
            step.title = t;
        }
        if let Some(e) = edit.expected {
            step.expected = e;
        }
        if let Some(r) = edit.risk {
            step.risk = r;
        }
        // The new definition starts over: nothing an earlier attempt left
        // on the row (a waiting approval, a failure, an output) answers
        // for it.
        self.db
            .conn()
            .execute(
                "UPDATE plan_steps SET title = ?3, tool = ?4, arguments = ?5, files = ?6, expected = ?7, risk = ?8, updated_at = ?9, \
                 status = 'pending', output = '', approval_id = '', failure_kind = '' WHERE plan_id = ?1 AND idx = ?2",
                params![
                    id,
                    idx as i64,
                    step.title,
                    step.tool,
                    step.arguments.to_string(),
                    serde_json::to_string(&step.files).unwrap_or_default(),
                    step.expected,
                    step.risk.as_str(),
                    to_rfc3339(now),
                ],
            )
            .db()?;
        let new_status = match plan.status {
            PlanStatus::Draft => PlanStatus::Draft,
            _ => PlanStatus::PendingApproval,
        };
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = ?2, approved_steps_json = '', approved_hash = '', deviation = '', updated_at = ?3 WHERE id = ?1",
                params![id, new_status.as_str(), to_rfc3339(now)],
            )
            .db()?;
        self.db.audit(
            &format!("plan:{id}"),
            "plan_edited",
            &format!(
                "编辑步骤 {step_id}，计划 v{} → v{}，回到 {}",
                plan.version,
                plan.version + 1,
                new_status.as_str()
            ),
        )?;
        // Edited plans re-enter the queue: approving the old version must
        // not approve the new one. Submitting a fresh entry rejects the
        // previous pending entry for this plan. A draft stays a draft and
        // submits nothing.
        if new_status == PlanStatus::PendingApproval {
            let plan = self.get(id)?.unwrap();
            crate::approval::submit_plan_approval(self.db, &plan, now)?;
        }
        Ok(self.get(id)?.unwrap())
    }

    /// Steps of a plan as stored at approval time (canonical JSON).
    pub fn approved_steps(&self, plan: &Plan) -> Result<Vec<crate::plan::PlanStep>> {
        if plan.approved_steps_json.is_empty() {
            return Ok(Vec::new());
        }
        let raw: Vec<String> = serde_json::from_str(&plan.approved_steps_json)
            .map_err(|e| Error::Storage(format!("plan {} 的批准快照损坏：{e}", plan.id)))?;
        raw.iter()
            .map(|s| {
                serde_json::from_str(s)
                    .map_err(|e| Error::Storage(format!("plan {} 的批准快照损坏：{e}", plan.id)))
            })
            .collect()
    }

    /// Mark a plan as needing re-approval, with the deviation recorded.
    pub fn flag_deviation(&self, id: &str, deviation: &str, now: &Timestamp) -> Result<()> {
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = 'needs_reapproval', deviation = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, deviation, to_rfc3339(now)],
            )
            .db()?;
        self.db
            .audit(&format!("plan:{id}"), "plan_deviation", deviation)?;
        // Deviation needs a fresh human decision: submit the re-approval
        // entry now (rejecting any pending entry for this plan).
        let plan = self
            .get(id)?
            .ok_or_else(|| Error::Storage(format!("plan {id} vanished after flag")))?;
        crate::approval::submit_plan_approval(self.db, &plan, now)?;
        Ok(())
    }

    /// Move an approved plan into `executing` (run start) or back to
    /// `approved` (run paused because a step needs a gate approval).
    pub fn set_running(&self, id: &str, running: bool, now: &Timestamp) -> Result<()> {
        self.set_status(
            id,
            if running {
                PlanStatus::Executing
            } else {
                PlanStatus::Approved
            },
            now,
        )
    }

    /// Mark a plan completed. A finished plan has no current step.
    pub fn mark_completed(&self, id: &str, now: &Timestamp) -> Result<()> {
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = 'completed', current_step = '', updated_at = ?2 WHERE id = ?1",
                params![id, to_rfc3339(now)],
            )
            .db()?;
        self.db.audit(
            &format!("plan:{id}"),
            "plan_completed",
            "计划全部步骤执行完毕",
        )?;
        Ok(())
    }

    /// An approval a step was waiting on was reconciled as not applied:
    /// a step that still refers to it (waiting on it, or failed on it)
    /// goes back to pending, so a resumed run carries it out again instead
    /// of waiting on the old approval. A step referring to another
    /// approval (a newer attempt) is left alone.
    pub fn release_approval(&self, approval_id: &str, now: &Timestamp) -> Result<()> {
        if approval_id.is_empty() {
            return Ok(());
        }
        self.db
            .conn()
            .execute(
                "UPDATE plan_steps SET status = 'pending', approval_id = '', failure_kind = '', updated_at = ?2 \
                 WHERE approval_id = ?1 AND status IN ('awaiting_approval', 'failed')",
                params![approval_id, to_rfc3339(now)],
            )
            .db()?;
        Ok(())
    }

    /// Record one step's outcome. `output` is stored verbatim (callers must
    /// not put secrets in tool output — dispatch already redacts audit
    /// details; step output is the tool's own result text).
    pub fn record_step(
        &self,
        plan_id: &str,
        idx: usize,
        status: StepStatus,
        output: &str,
        approval_id: Option<&str>,
        now: &Timestamp,
    ) -> Result<()> {
        self.record_step_classified(plan_id, idx, status, output, approval_id, None, now)
    }

    /// Record a step's outcome, with its failure kind when it failed
    /// (task 6). The kind is stored on the step row so the plan card
    /// and the worker can route on it without re-parsing the output.
    /// Eight parameters because the call sites already pass the six
    /// record fields plus the kind; a struct would hide the call.
    #[allow(clippy::too_many_arguments)]
    pub fn record_step_classified(
        &self,
        plan_id: &str,
        idx: usize,
        status: StepStatus,
        output: &str,
        approval_id: Option<&str>,
        failure_kind: Option<FailureKind>,
        now: &Timestamp,
    ) -> Result<()> {
        let kind = failure_kind.map(|k| k.as_str()).unwrap_or("");
        self.db
            .conn()
            .execute(
                "UPDATE plan_steps SET status = ?3, output = ?4, approval_id = ?5, failure_kind = ?7, updated_at = ?6 WHERE plan_id = ?1 AND idx = ?2",
                params![plan_id, idx as i64, status.as_str(), output, approval_id.unwrap_or(""), to_rfc3339(now), kind],
            )
            .db()?;
        Ok(())
    }

    /// Reset one step for a local replan (task 6): apply the new
    /// definition when given, then clear the execution state so the
    /// next run executes it again. The old output is gone from the
    /// row (the diff and the event log keep what it was); the old
    /// receipt stays in the action ledger for audit. Unlike
    /// `edit_step` this works on an executing plan — a replan is
    /// exactly a mid-flight correction.
    pub fn reset_step(
        &self,
        plan_id: &str,
        idx: usize,
        edit: Option<&StepEdit>,
        now: &Timestamp,
    ) -> Result<()> {
        if let Some(e) = edit {
            let plan = self
                .get(plan_id)?
                .ok_or_else(|| Error::NotFound(format!("plan {plan_id} 不存在")))?;
            let mut step = plan.steps[idx].clone();
            if let Some(t) = e.tool.clone() {
                step.tool = t;
            }
            if let Some(a) = e.arguments.clone() {
                step.arguments = a;
            }
            if let Some(f) = e.files.clone() {
                step.files = f;
            }
            if let Some(t) = e.title.clone() {
                step.title = t;
            }
            if let Some(x) = e.expected.clone() {
                step.expected = x;
            }
            if let Some(r) = e.risk {
                step.risk = r;
            }
            self.db
                .conn()
                .execute(
                    "UPDATE plan_steps SET title = ?3, tool = ?4, arguments = ?5, files = ?6, expected = ?7, risk = ?8, updated_at = ?9 WHERE plan_id = ?1 AND idx = ?2",
                    params![
                        plan_id,
                        idx as i64,
                        step.title,
                        step.tool,
                        step.arguments.to_string(),
                        serde_json::to_string(&step.files).unwrap_or_default(),
                        step.expected,
                        step.risk.as_str(),
                        to_rfc3339(now),
                    ],
                )
                .db()?;
        }
        self.db
            .conn()
            .execute(
                "UPDATE plan_steps SET status = 'pending', output = '', approval_id = '', failure_kind = '', updated_at = ?3 WHERE plan_id = ?1 AND idx = ?2",
                params![plan_id, idx as i64, to_rfc3339(now)],
            )
            .db()?;
        Ok(())
    }

    /// Clear the approved snapshot and send the plan back for a fresh
    /// approval round (task 6 replan, same rule as an edit): the new
    /// version must be approved before it runs — the old approval
    /// never covers changed steps.
    pub fn clear_approval_snapshot(&self, plan_id: &str, now: &Timestamp) -> Result<()> {
        self.db
            .conn()
            .execute(
                "UPDATE plans SET status = 'pending_approval', approved_steps_json = '', approved_hash = '', deviation = '', updated_at = ?2 WHERE id = ?1",
                params![plan_id, to_rfc3339(now)],
            )
            .db()?;
        Ok(())
    }
}
