//! The task list / detail projection (task 5): one read path for the
//! CLI (`task list` / `task show`) and the daemon API (`GET /v1/tasks`
//! ...). The ledger is the only source; the view never keeps its own
//! state, so the two clients cannot drift apart. A task appears
//! exactly once: the list is a `SELECT` over `tasks`, and the detail
//! is keyed by task id — a duplicate row is a bug, not a display
//! choice.

use super::task_waiting::wait_reason;
use hatch_core::{Error, Result};
use hatch_plan::PlanStore;
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_store::Db;
use hatch_tasks::{
    DelegationStore, ExecStatus, Task, TaskApprovals, TaskContextStore, TaskStatus, TaskStore,
    UnitStore,
};
use serde::Serialize;

/// One row of `task list` — and one element of `GET /v1/tasks`.
#[derive(Clone, Debug, Serialize)]
pub struct TaskSummary {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub status: String,
    /// What a blocked task waits on (`approval`, `model`, `confirm` …).
    pub blocked_kind: String,
    /// Why a waiting task waits, see [`waiting_reason`].
    pub waiting_reason: String,
    pub plan_version: u64,
    pub steps_done: usize,
    pub steps_total: usize,
    pub pending_approvals: usize,
    pub lease_owner: String,
    pub created_at: String,
    pub updated_at: String,
}

/// One step of the plan card — `task show` and `GET /v1/tasks/{id}`.
#[derive(Clone, Debug, Serialize)]
pub struct TaskStepView {
    pub step_id: String,
    pub title: String,
    pub tool: String,
    pub expected: String,
    pub status: String,
    pub attempts: u32,
    pub approval_id: String,
    pub receipt_id: String,
    pub output: String,
    /// How the step failed (task 6): '' = not failed, otherwise
    /// `transient` / `permanent` / `needs_human`.
    pub failure_kind: String,
}

/// One bound approval — `task show` and `GET /v1/tasks/{id}`.
#[derive(Clone, Debug, Serialize)]
pub struct TaskApprovalView {
    pub id: String,
    pub step_id: String,
    pub plan_version: u64,
    pub status: String,
}

/// One delegated child — `task show` and `GET /v1/tasks/{id}`.
#[derive(Clone, Debug, Serialize)]
pub struct TaskChildView {
    pub child_task: String,
    pub step_id: String,
    /// The delegation's own status: delegated / running / done /
    /// failed / cancelled / consumed / superseded.
    pub status: String,
    /// The child task's lifecycle status.
    pub child_status: String,
}

/// The full detail — `task show` and `GET /v1/tasks/{id}`.
#[derive(Clone, Debug, Serialize)]
pub struct TaskDetail {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub status: String,
    /// Mail source (M2, schema v15): `fixture` / `gmail` / ''.
    pub source: String,
    /// Execution driver (T02): `live` / `scripted` / '' (not recorded).
    pub driver: String,
    pub plan_id: String,
    pub plan_version: u64,
    pub plan_status: String,
    /// Historical verification reports; mode and version are explicit.
    pub verification: Vec<hatch_plan::verification::VerificationReport>,
    pub goal: String,
    pub blocked_kind: String,
    /// Why a waiting task waits, see [`waiting_reason`].
    pub waiting_reason: String,
    pub error: String,
    /// What the result lacks, and why, when part of the work failed.
    pub gaps: Vec<String>,
    pub retries: u32,
    pub max_retries: u32,
    pub max_model_calls: u64,
    /// Calls made to a model, which the budget is for.
    pub model_calls: u64,
    /// Calls the offline script answered: no model, no budget.
    pub simulated_calls: u64,
    /// The part of `model_calls` from before the two were kept apart whose
    /// origin nobody can tell: not proof that a model was called.
    pub undetermined_calls: u64,
    pub lease_owner: String,
    pub lease_generation: u64,
    pub lease_expires_at: String,
    pub steps_done: usize,
    pub steps_total: usize,
    pub current_step: String,
    pub steps: Vec<TaskStepView>,
    pub approvals: Vec<TaskApprovalView>,
    /// Delegated children (task 7): one row per (parent, step)
    /// delegation, with the child task's own status. Empty for tasks
    /// that never delegated.
    pub children: Vec<TaskChildView>,
    /// The long-task context (task 6), when one was saved: goal,
    /// facts, hard constraints, evidence and open items, plus the
    /// remaining model-call budget. `None` when no context exists.
    pub context: Option<TaskContextView>,
    pub created_at: String,
    pub updated_at: String,
}

/// The long-task context as shown on the plan card — `task show` and
/// `GET /v1/tasks/{id}`.
#[derive(Clone, Debug, Serialize)]
pub struct TaskContextView {
    pub goal: String,
    pub facts: Vec<String>,
    pub constraints: Vec<String>,
    pub evidence: Vec<String>,
    pub open_items: Vec<String>,
    /// Remaining model calls; `None` when the budget is unlimited.
    pub remaining_model_calls: Option<u64>,
}

/// Summarize one task: step progress + pending approvals, read
/// straight from the ledger (steps, approvals). No second state.
pub fn summarize(db: &Db, task: &Task) -> Result<TaskSummary> {
    let steps = UnitStore::new(db).list_steps(&task.id)?;
    let done = steps
        .iter()
        .filter(|s| s.status == ExecStatus::Done)
        .count();
    Ok(TaskSummary {
        id: task.id.clone(),
        kind: task.kind.clone(),
        title: task.title.clone(),
        status: task.status.as_str().to_string(),
        blocked_kind: task.blocked_kind.as_str().to_string(),
        waiting_reason: waiting_reason(db, task)?.to_string(),
        plan_version: task.plan_version,
        steps_done: done,
        steps_total: steps.len(),
        pending_approvals: pending_approvals(db, &task.id)?,
        lease_owner: task.lease_owner.clone(),
        created_at: task.created_at.clone(),
        updated_at: task.updated_at.clone(),
    })
}

/// List summaries, newest first — the same projection the API serves.
pub fn list_summaries(
    db: &Db,
    status: Option<TaskStatus>,
    limit: usize,
) -> Result<Vec<TaskSummary>> {
    let store = TaskStore::new(db);
    let mut out = Vec::new();
    for task in store.list(status, limit)? {
        out.push(summarize(db, &task)?);
    }
    Ok(out)
}

/// Why a waiting task waits (see [`wait_reason`]); empty for a task that
/// is not waiting.
fn waiting_reason(db: &Db, task: &Task) -> Result<&'static str> {
    Ok(match task.status {
        TaskStatus::Waiting => wait_reason(db, task)?.as_str(),
        _ => "",
    })
}

/// How many of the task's bound approvals are still pending.
fn pending_approvals(db: &Db, task_id: &str) -> Result<usize> {
    let mut count = 0;
    for a in TaskApprovals::new(db).for_task(task_id)? {
        if approval_status(db, &a.approval_id) == Some(ApprovalStatus::Pending) {
            count += 1;
        }
    }
    Ok(count)
}

/// The approval's status; `None` when the queue no longer knows it
/// (orphan — the view shows "unknown" instead of failing).
pub(crate) fn approval_status(db: &Db, approval_id: &str) -> Option<ApprovalStatus> {
    ApprovalQueue::new(db)
        .get(approval_id)
        .ok()
        .map(|a| a.status)
}

/// The full detail for one task: steps with their acceptance, the
/// current step, bound approvals with their status, and the plan's
/// goal + status when the task runs a plan.
pub fn detail(db: &Db, task_id: &str) -> Result<TaskDetail> {
    let store = TaskStore::new(db);
    let task = store
        .get(task_id)?
        .ok_or_else(|| Error::NotFound(format!("task {task_id} 不存在")))?;
    let units = UnitStore::new(db);
    let steps = units.list_steps(task_id)?;
    let done = steps
        .iter()
        .filter(|s| s.status == ExecStatus::Done)
        .count();
    let current_step = steps
        .iter()
        .find(|s| s.status != ExecStatus::Done)
        .map(|s| s.step_id.clone())
        .unwrap_or_default();
    let mut plan_status = String::new();
    let mut goal = String::new();
    if !task.plan_id.is_empty() {
        match PlanStore::new(db).get(&task.plan_id)? {
            Some(plan) => {
                plan_status = plan.status.as_str().to_string();
                goal = plan.goal.clone();
            }
            None => plan_status = "unknown".to_string(),
        }
    }
    let approvals = TaskApprovals::new(db)
        .for_task(task_id)?
        .into_iter()
        .map(|a| TaskApprovalView {
            id: a.approval_id.clone(),
            step_id: a.step_id.clone(),
            plan_version: a.plan_version,
            status: approval_status(db, &a.approval_id)
                .map(|s| s.as_str().to_string())
                .unwrap_or_else(|| "unknown".to_string()),
        })
        .collect();
    let model_calls = units.total_model_calls(task_id)?;
    let simulated_calls = units.total_simulated_calls(task_id)?;
    let context_store = TaskContextStore::new(db);
    let context = match context_store.load(task_id)? {
        Some(ctx) => {
            let view = context_store.view(task_id, task.max_model_calls)?;
            Some(TaskContextView {
                goal: ctx.goal.clone(),
                facts: ctx.facts.clone(),
                constraints: ctx.constraints.clone(),
                evidence: ctx
                    .evidence
                    .iter()
                    .map(|e| {
                        if e.detail.is_empty() {
                            format!("{}:{}", e.kind, e.id)
                        } else {
                            format!("{}:{} — {}", e.kind, e.id, e.detail)
                        }
                    })
                    .collect(),
                open_items: ctx.open_items.clone(),
                remaining_model_calls: view.remaining_budget,
            })
        }
        None => None,
    };
    Ok(TaskDetail {
        id: task.id.clone(),
        kind: task.kind.clone(),
        title: task.title.clone(),
        status: task.status.as_str().to_string(),
        source: task.source.clone(),
        driver: super::task_run_params::RunParams::load(db, task_id)?
            .and_then(|p| p.driver)
            .map(|d| d.as_str().to_string())
            .unwrap_or_default(),
        plan_id: task.plan_id.clone(),
        plan_version: task.plan_version,
        plan_status,
        verification: hatch_plan::verification::VerificationStore::new(db).reports(&task.plan_id)?,
        goal,
        blocked_kind: task.blocked_kind.as_str().to_string(),
        waiting_reason: waiting_reason(db, &task)?.to_string(),
        error: task.error.clone(),
        gaps: super::task_gaps::of_task(db, task_id)?,
        retries: task.retries,
        max_retries: task.max_retries,
        max_model_calls: task.max_model_calls,
        model_calls,
        simulated_calls,
        undetermined_calls: units.total_undetermined_calls(task_id)?,
        lease_owner: task.lease_owner.clone(),
        lease_generation: task.lease_generation,
        lease_expires_at: task.lease_expires_at.clone(),
        steps_done: done,
        steps_total: steps.len(),
        current_step,
        steps: steps
            .into_iter()
            .map(|s| TaskStepView {
                step_id: s.step_id,
                title: s.title,
                tool: s.tool,
                expected: s.expected,
                status: s.status.as_str().to_string(),
                attempts: s.attempts,
                approval_id: s.approval_id,
                receipt_id: s.receipt_id,
                output: s.output,
                failure_kind: s.failure_kind,
            })
            .collect(),
        approvals,
        children: DelegationStore::new(db)
            .list_for_parent(task_id)?
            .into_iter()
            .map(|d| {
                let child_status = store
                    .get(&d.child_task)
                    .ok()
                    .flatten()
                    .map(|t| t.status.as_str().to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                TaskChildView {
                    child_task: d.child_task,
                    step_id: d.step_id,
                    status: d.status.as_str().to_string(),
                    child_status,
                }
            })
            .collect(),
        context,
        created_at: task.created_at.clone(),
        updated_at: task.updated_at.clone(),
    })
}

fn status_cn_str(s: &str) -> &'static str {
    match s {
        "queued" => "queued（排队）",
        "running" => "running（运行中）",
        "waiting" => "waiting（等待中）",
        "blocked" => "blocked（阻塞）",
        "done" => "done（完成）",
        "failed" => "failed（失败）",
        "cancelled" => "cancelled（已取消）",
        _ => "unknown（未知）",
    }
}

/// The done mark for a step, in the Claude Code plan-card shape the
/// user asked for (2026-11-10): a step list with a mark per step.
fn step_mark(status: &str) -> &'static str {
    match status {
        "done" => "✔",
        "running" => "▶",
        "failed" => "✗",
        _ => "○",
    }
}

/// One line per task for `task list`.
pub fn render_summary_line(s: &TaskSummary) -> String {
    let lease = if s.lease_owner.is_empty() {
        "-".to_string()
    } else {
        s.lease_owner.clone()
    };
    format!(
        "{}  {}  {}  {}  v{}  {}/{} 步  待审批 {}  lease={}",
        s.id,
        s.kind,
        s.title,
        if s.blocked_kind.is_empty() {
            s.status.clone()
        } else {
            format!("{}({})", s.status, s.blocked_kind)
        },
        s.plan_version,
        s.steps_done,
        s.steps_total,
        s.pending_approvals,
        lease
    )
}

/// The plan card for `task show`: goal, steps with acceptance +
/// current step + done marks + per-step receipt/evidence, plan
/// version, approvals with status, blocked reason.
pub fn render_detail(d: &TaskDetail) -> String {
    let mut out = String::new();
    out.push_str(&format!("task {}  {}\n", d.id, status_cn_str(&d.status)));
    out.push_str(&format!("kind: {}  title: {}\n", d.kind, d.title));
    if !d.source.is_empty() {
        out.push_str(&format!("来源：{}\n", d.source));
    }
    if d.plan_id.is_empty() {
        out.push_str(&format!(
            "plan: v{}  budget: {} 次模型调用（0 = 不限）\n",
            d.plan_version, d.max_model_calls
        ));
    } else {
        out.push_str(&format!(
            "plan: {} v{}（{}）  budget: {} 次模型调用（0 = 不限）\n",
            d.plan_id, d.plan_version, d.plan_status, d.max_model_calls
        ));
    }
    if !d.goal.is_empty() {
        out.push_str(&format!("目标：{}\n", d.goal));
    }
    out.push_str(&format!(
        "retries: {}/{}  error: {}\n",
        d.retries, d.max_retries, d.error
    ));
    if !d.gaps.is_empty() {
        out.push_str("结果不完整：\n");
        for gap in &d.gaps {
            out.push_str(&format!("  - {gap}\n"));
        }
    }
    if !d.lease_owner.is_empty() {
        out.push_str(&format!(
            "lease: {} (generation {}, expires {})\n",
            d.lease_owner, d.lease_generation, d.lease_expires_at
        ));
    }
    if !d.blocked_kind.is_empty() {
        out.push_str(&format!("blocked: {}\n", d.blocked_kind));
    }
    out.push_str(&format!("模型调用：{} 次\n", d.model_calls));
    if d.undetermined_calls > 0 {
        out.push_str(&format!(
            "  其中 {} 次是升级前的历史记录，无法判定是真实模型还是离线脚本，不能当作供应商调用\n",
            d.undetermined_calls
        ));
    }
    if d.simulated_calls > 0 {
        out.push_str(&format!("离线模拟调用：{} 次（不调用模型，不计入预算）\n", d.simulated_calls));
    }
    // Task 6: the long-task context, when one was saved — hard
    // constraints, open items and the remaining budget survive
    // compression, so they are shown from the ledger, not the summary.
    if let Some(ctx) = &d.context {
        out.push_str("长任务上下文：\n");
        if !ctx.constraints.is_empty() {
            out.push_str("  硬约束：\n");
            for c in &ctx.constraints {
                out.push_str(&format!("    - {c}\n"));
            }
        }
        if !ctx.facts.is_empty() {
            out.push_str("  关键事实：\n");
            for f in &ctx.facts {
                out.push_str(&format!("    - {f}\n"));
            }
        }
        if !ctx.open_items.is_empty() {
            out.push_str("  未完成事项：\n");
            for item in &ctx.open_items {
                out.push_str(&format!("    - {item}\n"));
            }
        }
        match ctx.remaining_model_calls {
            Some(r) => out.push_str(&format!("  剩余预算：{r} 次模型调用\n")),
            None => out.push_str("  剩余预算：不限\n"),
        }
    }
    for r in &d.verification {
        if r.version == d.plan_version as i64 {
            out.push_str(&format!("验证 {} 第 {} 轮：{:?}（{:?}）{}\n", r.step_id, r.attempt, r.verdict, r.mode, r.reason()));
        }
    }
    out.push_str(&format!("步骤 {}/{}：\n", d.steps_done, d.steps_total));
    for step in &d.steps {
        let current = if step.step_id == d.current_step {
            "（当前）"
        } else {
            ""
        };
        out.push_str(&format!(
            "  {} {} {}（尝试 {} 次）{}\n",
            step_mark(&step.status),
            step.step_id,
            step.title,
            step.attempts,
            current
        ));
        if !step.expected.is_empty() {
            out.push_str(&format!("    预期：{}\n", step.expected));
        }
        if !step.output.is_empty() {
            out.push_str(&format!("    输出：{}\n", step.output));
        }
        let extra = [
            (!step.approval_id.is_empty()).then(|| format!("approval={}", step.approval_id)),
            (!step.receipt_id.is_empty()).then(|| format!("receipt={}", step.receipt_id)),
            // Task 6: a failed step names its kind, so the card shows
            // whether it waits, retries or needs a human.
            (!step.failure_kind.is_empty()).then(|| {
                let label = hatch_plan::FailureKind::parse(&step.failure_kind)
                    .map(|k| k.label())
                    .unwrap_or("失败");
                format!("失败类型：{label}")
            }),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        if !extra.is_empty() {
            out.push_str(&format!("    {extra}\n"));
        }
    }
    if !d.approvals.is_empty() {
        out.push_str("审批：\n");
        for a in &d.approvals {
            out.push_str(&format!(
                "  {}（步骤 {}，v{}）{}\n",
                a.id, a.step_id, a.plan_version, a.status
            ));
        }
    }
    if !d.children.is_empty() {
        out.push_str("子任务：\n");
        for c in &d.children {
            out.push_str(&format!(
                "  {}（步骤 {}）{} / 子任务{}\n",
                c.child_task, c.step_id, c.status, c.child_status
            ));
        }
    }
    out
}
