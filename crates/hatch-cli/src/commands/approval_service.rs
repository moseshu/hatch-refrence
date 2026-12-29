//! One task-bound execution service, shared by the three paths that
//! can run an approved action:
//!
//! * the CLI (`hatch approvals approve`),
//! * the HTTP API (`POST /v1/approvals/{id}/approve`),
//! * the worker recovery path (a resume picks up an approval that was
//!   decided but never executed — e.g. the process died between the
//!   decision and the execution — and runs it here).
//!
//! Every path goes through the same checks, in the same order:
//!
//! 1. the approval must still be pending (approve) or approved and
//!    unexecuted (recovery);
//! 2. a task-bound approval is only valid at the plan version it was
//!    bound to — a newer version invalidates it first, so no other
//!    path can execute it either (M1 §10.2);
//! 3. a cancelled task's approvals never execute;
//! 4. the executors are the server's, or for a fixture run those of
//!    its own made-up world, whatever is configured (T02). An action
//!    nothing here can carry out is refused before it is decided, and
//!    so is a `--dry-run` of one that has no stand-in;
//! 5. a write that may repeat an earlier one nobody knows the end of is
//!    not approved like any other: the user has to settle that one, or say
//!    that they want another one done (T09a);
//! 6. the execution itself runs through [`execute_approved`], so the
//!    idempotency ledger, the 72h TTL and the approval snapshot keep
//!    their semantics: a second attempt reports `AlreadyDone`, a
//!    crashed mid-flight attempt reports `Ambiguous` and is never
//!    retried automatically.
//!
//! The service lives in `hatch-cli` on purpose: the checks need the
//! task ledger (`hatch-tasks`) and the executors (`hatch-tools`) at
//! the same time, and `hatch-tools` must not depend on `hatch-tasks`
//! (the M1 layering rule). No other crate grows a second approval
//! path — the chat auto-allow path (`route_action`) decides and
//! executes atomically inside one request, so the stale-version and
//! cancel windows do not apply to it the same way.

use super::task_driver::is_fixture_run;
use crate::app::App;
use hatch_core::time::Timestamp;
use hatch_core::{Error, Result};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_tasks::{Task, TaskApprovals, TaskStatus, TaskStore};
use hatch_tools::{execute_approved, write_gate, ExecContext, ExecOutcome};

/// What the service did. `Refused` means nothing was decided and
/// nothing executed (the approval may have been invalidated as part
/// of the refusal); the other four mirror [`ExecOutcome`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceOutcome {
    Executed(String),
    AlreadyDone(String),
    Ambiguous(String),
    Failed(String),
    /// The definition the approval was granted for changed or vanished
    /// before execution; the approval is void and nothing ran.
    Invalidated(String),
    Refused(String),
}

impl ServiceOutcome {
    /// The wire name used by the HTTP response (`outcome`).
    pub fn outcome_str(&self) -> &'static str {
        match self {
            ServiceOutcome::Executed(_) => "executed",
            ServiceOutcome::AlreadyDone(_) => "already_done",
            ServiceOutcome::Ambiguous(_) => "ambiguous",
            ServiceOutcome::Failed(_) => "failed",
            ServiceOutcome::Invalidated(_) => "invalidated",
            ServiceOutcome::Refused(_) => "refused",
        }
    }

    /// Human-readable detail (the executor result or the refusal).
    pub fn detail(&self) -> &str {
        match self {
            ServiceOutcome::Executed(r)
            | ServiceOutcome::AlreadyDone(r)
            | ServiceOutcome::Ambiguous(r)
            | ServiceOutcome::Failed(r)
            | ServiceOutcome::Invalidated(r)
            | ServiceOutcome::Refused(r) => r,
        }
    }
}

/// The guard's verdict: proceed with the bound task (or with no task
/// when the approval is not task-bound), or refuse with a reason.
enum Guard {
    Proceed(Option<Box<Task>>),
    Refused(String),
}

/// The unified approval execution service. Built on `&App` because
/// executor selection needs the app's configuration.
pub struct ApprovalService<'a> {
    app: &'a App,
    /// One more executor, standing for whatever the server is given.
    #[cfg(test)]
    pub(super) extra: Option<std::sync::Arc<dyn hatch_tools::ActionExecutor>>,
}

impl<'a> ApprovalService<'a> {
    pub fn new(app: &'a App) -> Self {
        Self {
            app,
            #[cfg(test)]
            extra: None,
        }
    }

    /// Approve (decide) and execute: the CLI and HTTP entry point.
    pub fn approve_and_execute(
        &self,
        id: &str,
        note: &str,
        dry_run: bool,
        now: &Timestamp,
    ) -> Result<ServiceOutcome> {
        self.approve_as(id, note, dry_run, None, now)
    }

    /// [`Self::approve_and_execute`], where the user `by` also knows that the
    /// approval may repeat the writes it is shown with (see
    /// [`hatch_tools::write_gate`]) and wants it done as another one.
    pub fn approve_independent(
        &self,
        id: &str,
        note: &str,
        dry_run: bool,
        by: &str,
        now: &Timestamp,
    ) -> Result<ServiceOutcome> {
        self.approve_as(id, note, dry_run, Some(by), now)
    }

    fn approve_as(
        &self,
        id: &str,
        note: &str,
        dry_run: bool,
        independent: Option<&str>,
        now: &Timestamp,
    ) -> Result<ServiceOutcome> {
        let q = ApprovalQueue::new(&self.app.db);
        let current = q.get(id)?.status;
        if current != ApprovalStatus::Pending {
            return Ok(ServiceOutcome::Refused(self.closed(id, "不会再次执行", now)?));
        }
        let task = match self.guard(id, now)? {
            Guard::Refused(reason) => return Ok(ServiceOutcome::Refused(reason)),
            Guard::Proceed(task) => task,
        };
        // Before the decision, so an approval that cannot be carried out for
        // now is not used up.
        if let Some(reason) = self.not_permitted(id, task.as_deref(), dry_run, now)? {
            return Ok(ServiceOutcome::Refused(reason));
        }
        // Decided, revised or cancelled by someone else since it was read:
        // a refusal like the one above, not a malformed request, and nothing
        // that decision was made on is touched.
        // What the user may not know stands against it is checked in the same
        // transaction, so nothing comes in between.
        let exec = self.executors_for(task.as_deref())?;
        let decided = self.app.db.transaction(|_| {
            if q.get(id)?.status != ApprovalStatus::Pending {
                return Ok(Err(self.closed(id, "不会再次执行", now)?));
            }
            if let Some(why) = write_gate::objection(&self.app.db, &exec, id, independent.is_some(), now)? {
                return Ok(Err(why));
            }
            if let Some(by) = independent {
                q.accept_risks(id, by, now)?;
            }
            q.decide(id, true, note, now).map(Ok)
        });
        let status = match decided {
            Ok(Ok(status)) => status,
            Ok(Err(why)) => return Ok(ServiceOutcome::Refused(why)),
            Err(e) => {
                if q.get(id)?.status == ApprovalStatus::Pending {
                    return Err(e);
                }
                return Ok(ServiceOutcome::Refused(self.closed(id, "不会再次执行", now)?));
            }
        };
        if status != ApprovalStatus::Approved {
            return Ok(ServiceOutcome::Refused(format!(
                "审批 {id} 状态为 {}（过期的审批永远不会执行）",
                status.as_str()
            )));
        }
        self.execute_decided_with(id, task.as_deref(), now)
    }

    /// Reject a pending approval: the CLI and HTTP entry point. The inner
    /// error says why there was nothing left to decide.
    pub fn reject(
        &self,
        id: &str,
        note: &str,
        now: &Timestamp,
    ) -> Result<std::result::Result<ApprovalStatus, String>> {
        let q = ApprovalQueue::new(&self.app.db);
        if q.get(id)?.status == ApprovalStatus::Pending {
            match q.decide(id, false, note, now) {
                Ok(status) => return Ok(Ok(status)),
                Err(e) if q.get(id)?.status == ApprovalStatus::Pending => return Err(e),
                Err(_) => {}
            }
        }
        Ok(Err(self.closed(id, "无需再次决定", now)?))
    }

    /// Why approval `id`, no longer open, is not acted on. A decision names
    /// one exact version: one made on a revised version is told which
    /// version is current, never applied to it.
    fn closed(&self, id: &str, consequence: &str, now: &Timestamp) -> Result<String> {
        let q = ApprovalQueue::new(&self.app.db);
        let status = q.get(id)?.status_at(now);
        let why = q.closed_by_proposer(id, now)?.map(|w| format!("。{w}")).unwrap_or_default();
        Ok(format!("审批 {id} 当前状态为 {}，{consequence}{why}", status.as_str()))
    }

    /// Execute an already-decided approval: the worker recovery path.
    /// Only an approval in `Approved` state can be recovered this
    /// way; anything else is refused without executing.
    pub fn execute_decided(&self, id: &str, now: &Timestamp) -> Result<ServiceOutcome> {
        let q = ApprovalQueue::new(&self.app.db);
        let current = q.get(id)?.status;
        if current != ApprovalStatus::Approved {
            return Ok(ServiceOutcome::Refused(
                self.closed(id, "不能执行（只有已批准未执行的审批可以恢复执行）", now)?,
            ));
        }
        let task = match self.guard(id, now)? {
            Guard::Refused(reason) => return Ok(ServiceOutcome::Refused(reason)),
            Guard::Proceed(task) => task,
        };
        self.execute_decided_with(id, task.as_deref(), now)
    }

    /// Settle every decided-but-unexecuted approval linked to a task,
    /// oldest first. Called by the worker right after it claims a
    /// task and before it dispatches any step, so a decision that was
    /// persisted before a crash is executed exactly once, through the
    /// same checks, instead of leaving the task waiting forever.
    /// Returns one outcome per settled approval; approvals in any
    /// other state are left alone.
    pub fn settle_task_approved(
        &self,
        task_id: &str,
        now: &Timestamp,
    ) -> Result<Vec<(String, ServiceOutcome)>> {
        let mut settled = Vec::new();
        for link in TaskApprovals::new(&self.app.db).for_task(task_id)? {
            let status = ApprovalQueue::new(&self.app.db)
                .get(&link.approval_id)?
                .status;
            if status == ApprovalStatus::Approved {
                let outcome = self.execute_decided(&link.approval_id, now)?;
                settled.push((link.approval_id, outcome));
            }
        }
        Ok(settled)
    }

    /// The task-bound guards, shared by the approve and recovery
    /// paths: a task-bound approval is only valid at the plan version
    /// it was bound to, and a cancelled task's approvals never run.
    /// A violation invalidates the approval first, so no other path
    /// can execute it either.
    fn guard(&self, id: &str, now: &Timestamp) -> Result<Guard> {
        let linked = TaskApprovals::new(&self.app.db).linked_version(id)?;
        let Some((task_id, version)) = linked else {
            return Ok(Guard::Proceed(None));
        };
        let task = TaskStore::new(&self.app.db)
            .get(&task_id)?
            .ok_or_else(|| Error::NotFound(format!("task {task_id} 不存在")))?;
        let q = ApprovalQueue::new(&self.app.db);
        if task.plan_version > version {
            let _ = q.invalidate(
                id,
                &format!("计划已变更为 v{}，此审批已失效", task.plan_version),
                now,
            );
            return Ok(Guard::Refused(format!(
                "{id} 已随计划版本失效（绑定于 v{version}，当前 v{}），不会执行。",
                task.plan_version
            )));
        }
        if task.status == TaskStatus::Cancelled {
            let _ = q.invalidate(id, "任务已取消，此审批已失效", now);
            return Ok(Guard::Refused(format!(
                "{id} 所属任务已取消，审批已失效，不会执行。"
            )));
        }
        Ok(Guard::Proceed(Some(Box::new(task))))
    }

    /// The executors for an approval of `task`: a fixture run's act on its
    /// own data, any other the server's.
    fn executors_for(&self, task: Option<&Task>) -> Result<hatch_tools::ExecutorRegistry> {
        let fixture = match task {
            Some(task) if is_fixture_run(&self.app.db, task)? => Some(self.app.db.sandbox(&task.id)?),
            _ => None,
        };
        let registry = match fixture {
            Some(data) => self.app.fixture_executors(data),
            None => self.app.executors(),
        }
        .map_err(|e| Error::Config(format!("执行器配置失败：{e}")))?;
        #[cfg(test)]
        let registry = self.extra.iter().cloned().fold(registry, hatch_tools::ExecutorRegistry::with);
        Ok(registry)
    }

    /// Why approval `id` would not be carried out now, if so.
    fn not_permitted(
        &self,
        id: &str,
        task: Option<&Task>,
        dry_run: bool,
        now: &Timestamp,
    ) -> Result<Option<String>> {
        let fixture = match task {
            Some(task) => is_fixture_run(&self.app.db, task)?,
            None => false,
        };
        if dry_run && !fixture {
            return Ok(Some(format!("审批 {id} 没有执行：这个动作会真实发生，没有可用的模拟方式；审批保持待决")));
        }
        let approval = ApprovalQueue::new(&self.app.db).get(id)?;
        let Some(exec) = self.executors_for(task)?.get(&approval.kind) else {
            return Ok(Some(format!(
                "审批 {id} 没有执行：hatch 没有能执行「{}」的功能。审批保持待决：请拒绝它；仍需要时，启用提供这项功能的 MCP 连接器后重新提出",
                approval.kind
            )));
        };
        let ctx = ExecContext {
            db: &self.app.db,
            now: *now,
            approval_id: id,
            origin: &approval.origin,
            cancel: None,
        };
        match exec.permitted(&approval.payload, &ctx) {
            Ok(()) => Ok(None),
            Err(Error::Denied(reason)) => Ok(Some(format!("审批 {id} 没有执行：{reason}"))),
            Err(e) => Err(e),
        }
    }

    fn execute_decided_with(
        &self,
        id: &str,
        task: Option<&Task>,
        now: &Timestamp,
    ) -> Result<ServiceOutcome> {
        let exec = self.executors_for(task)?;
        // MCP servers connect lazily. A standalone approval process (CLI,
        // HTTP API, worker recovery) has not connected them yet, so connect
        // first: the executor needs the live server to list its tools again
        // and check the approved version before calling.
        // Connecting reconciles the listing, which may withdraw the tool
        // and with it this approval.
        let q = ApprovalQueue::new(&self.app.db);
        if q.get(id)?.kind == "mcp_call" {
            self.app.mcp();
            let a = q.get(id)?;
            if a.status == ApprovalStatus::Invalidated {
                return Ok(ServiceOutcome::Invalidated(a.note));
            }
        }
        let outcome = match execute_approved(&self.app.db, &exec, id, now) {
            Err(Error::Denied(reason)) => {
                return Ok(ServiceOutcome::Refused(format!("审批 {id} 没有执行：{reason}")));
            }
            other => other?,
        };
        match outcome {
            ExecOutcome::Executed(r) => Ok(ServiceOutcome::Executed(r)),
            ExecOutcome::AlreadyDone(r) => Ok(ServiceOutcome::AlreadyDone(r)),
            ExecOutcome::Ambiguous(r) => Ok(ServiceOutcome::Ambiguous(r)),
            ExecOutcome::Failed(r) => Ok(ServiceOutcome::Failed(r)),
            ExecOutcome::Invalidated(r) => Ok(ServiceOutcome::Invalidated(r)),
            ExecOutcome::Reconfirm(why) => {
                Ok(ServiceOutcome::Refused(format!("审批 {id} 没有执行，已退回待决：{why}")))
            }
        }
    }
}
