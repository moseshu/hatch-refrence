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
//! 4. the executor is chosen by the bound task's source — a Gmail
//!    task sends with the Gmail sender, a fixture task lands in the
//!    outbox (M2), `--dry-run` always forces the outbox;
//! 5. the execution itself runs through [`execute_approved`], so the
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

use crate::app::App;
use hatch_connectors::mail::gmail::{GmailConfig, GmailSender};
use hatch_connectors::MailSender;
use hatch_core::time::Timestamp;
use hatch_core::{Error, Result};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_tasks::{Task, TaskApprovals, TaskStatus, TaskStore};
use hatch_tools::{execute_approved, ExecOutcome};
use std::sync::Arc;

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
/// executor selection needs the app's sender configuration.
pub struct ApprovalService<'a> {
    app: &'a App,
    #[cfg(test)]
    pub(super) sender_override: Option<Arc<dyn MailSender>>,
}

impl<'a> ApprovalService<'a> {
    pub fn new(app: &'a App) -> Self {
        Self {
            app,
            #[cfg(test)]
            sender_override: None,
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
        let q = ApprovalQueue::new(&self.app.db);
        let current = q.get(id)?.status;
        if current != ApprovalStatus::Pending {
            return Ok(ServiceOutcome::Refused(self.closed(id, "不会再次执行", now)?));
        }
        let task = match self.guard(id, now)? {
            Guard::Refused(reason) => return Ok(ServiceOutcome::Refused(reason)),
            Guard::Proceed(task) => task,
        };
        // Decided, revised or cancelled by someone else since it was read:
        // a refusal like the one above, not a malformed request.
        let status = match q.decide(id, true, note, now) {
            Ok(status) => status,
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
        self.execute_decided_with(id, task.as_deref(), dry_run, now)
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
    pub fn execute_decided(
        &self,
        id: &str,
        dry_run: bool,
        now: &Timestamp,
    ) -> Result<ServiceOutcome> {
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
        self.execute_decided_with(id, task.as_deref(), dry_run, now)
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
                let outcome = self.execute_decided(&link.approval_id, false, now)?;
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

    /// Choose the executor registry by the bound task's source (M2):
    /// a Gmail task sends with the Gmail sender, everything else uses
    /// the app's configured sender. `--dry-run` always forces the
    /// outbox, so a dry run can never send for real.
    fn executors_for(
        &self,
        task: Option<&Task>,
        dry_run: bool,
    ) -> Result<hatch_tools::ExecutorRegistry> {
        let app_exec = |dry_run: bool| {
            self.app
                .executors(dry_run)
                .map_err(|e| Error::Config(format!("执行器配置失败：{e}")))
        };
        let Some(task) = task else {
            return app_exec(dry_run);
        };
        if task.source == "gmail" && !dry_run {
            let gmail = || Arc::new(GmailSender::new(GmailConfig::cli_path())) as Arc<dyn MailSender>;
            #[cfg(test)]
            let sender = self.sender_override.clone().unwrap_or_else(gmail);
            #[cfg(not(test))]
            let sender = gmail();
            return self
                .app
                .executors_with_sender(dry_run, Some(sender))
                .map_err(|e| Error::Config(format!("执行器配置失败：{e}")));
        }
        app_exec(dry_run)
    }

    fn execute_decided_with(
        &self,
        id: &str,
        task: Option<&Task>,
        dry_run: bool,
        now: &Timestamp,
    ) -> Result<ServiceOutcome> {
        let exec = self.executors_for(task, dry_run)?;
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
        match execute_approved(&self.app.db, &exec, id, now)? {
            ExecOutcome::Executed(r) => Ok(ServiceOutcome::Executed(r)),
            ExecOutcome::AlreadyDone(r) => Ok(ServiceOutcome::AlreadyDone(r)),
            ExecOutcome::Ambiguous(r) => Ok(ServiceOutcome::Ambiguous(r)),
            ExecOutcome::Failed(r) => Ok(ServiceOutcome::Failed(r)),
            ExecOutcome::Invalidated(r) => Ok(ServiceOutcome::Invalidated(r)),
        }
    }
}
