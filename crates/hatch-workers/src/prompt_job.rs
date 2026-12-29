//! `agent_prompt` jobs: a stored prompt run as one unattended agent turn.
//!
//! This is the generic kind the `schedule_create` tool targets by default:
//! the prompt is data, the handler knows nothing about any particular job's
//! purpose. Lives here (not in the CLI) so evaluations drive the same code
//! the daemon runs.

use crate::scope_classes;
use crate::{deliver, make_router, record_usage, RouterFactory, WorkerOutputs};
use hatch_agent::{Agent, AgentConfig, RunOptions, SessionStore, StopReason};
use hatch_core::time::fmt_local;
use hatch_core::Error;
use hatch_policy::{
    execution_record, ActionEffect, ApprovalQueue, ApprovalStatus, AttentionPolicy, ExecutionRecord,
    Gatekeeper, LedgerAttempt, PolicyConfig,
};
use hatch_scheduler::{JobContext, JobHandler, JobOutcome, JobRun, JobStore, RunStatus, Trigger};
use hatch_tools::{ExecutorRegistry, Registry};
use std::sync::Arc;

/// Job kind handled by [`PromptWorker`].
pub const KIND: &str = hatch_tools::builtin::schedule::PROMPT_KIND;

/// Runs an `agent_prompt` job: one agent turn with the stored prompt,
/// in a per-job session, under a gatekeeper scoped to the job's
/// `scope` (out-of-scope external actions queue for approval, exactly
/// like the triage worker). The answer lands in worker outputs and is
/// delivered per the job's delivery setting.
pub struct PromptWorker {
    pub router: Option<RouterFactory>,
    pub policy: PolicyConfig,
    pub executors: Arc<ExecutorRegistry>,
    pub tools: Registry,
    pub attention: AttentionPolicy,
    pub user_name: String,
    pub user_email: String,
    pub max_steps: usize,
    pub max_tokens: Option<u32>,
    pub skills: Vec<String>,
    pub skill_tools: Option<Vec<String>>,
}

impl JobHandler for PromptWorker {
    fn run(&self, ctx: &JobContext) -> hatch_core::Result<JobOutcome> {
        let prompt = ctx
            .job
            .params
            .get("prompt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "agent_prompt job '{}' has no prompt in params",
                    ctx.job.name
                ))
            })?;
        let request = prompt.to_string();
        // A job reuses its session. Keep the local clock with each turn so
        // earlier references to "today" retain their original meaning.
        // The run facts come from the scheduler and the approval ledger,
        // never from the model, so a rerun can see what the job already
        // did instead of inferring it from its own earlier answers.
        let facts = run_facts(ctx.trigger, &ctx.now, &ctx.tz, &run_history(ctx)?);
        let prompt = format!(
            "本次定时任务触发时间：{}，时区 {}。本轮的“今天”等相对日期以此为准。\n{facts}\n\n{prompt}",
            fmt_local(&ctx.now, &ctx.tz),
            ctx.tz.name(),
        );
        let router = make_router(&self.router)
            .map_err(|why| Error::Config(format!("{why}，无法执行定时任务")))?;
        let gate = Gatekeeper::scoped(self.policy.clone(), scope_classes(&ctx.job.scope)?);
        let session = job_session(ctx)?;
        let origin = hatch_core::ids::run_origin(&format!("scheduled:{}", ctx.job.name), &ctx.operation()?);
        // Both act for whoever asked for the job, also once the job is gone.
        for of in [origin.as_str(), &format!("chat:{session}")] {
            hatch_store::lineage::record(&ctx.db.conn(), of, &format!("job:{}", ctx.job.id), &ctx.now)?;
        }
        let agent = Agent {
            db: ctx.db,
            router: &router,
            tools: &self.tools,
            executors: &self.executors,
            gate: &gate,
            config: AgentConfig {
                user_name: self.user_name.clone(),
                user_email: self.user_email.clone(),
                tz: ctx.tz,
                max_steps: self.max_steps,
                max_tokens: self.max_tokens,
                skills: self.skills.clone(),
                skill_tools: self.skill_tools.clone(),
                // Each firing is an operation of its own: what yesterday's
                // run did never stands for what today's is asked to do,
                // while the conversation (and its history) is shared. A
                // retry of a firing carries on its operation (recorded by
                // the engine, see `JobContext::operation`).
                origin: Some(origin),
                system_note: Some(SYSTEM_NOTE.into()),
                // The trigger-time line is not a date the user asked for:
                // checks of the model's actions against the user's words
                // read this (none is on until T10b replaces DateGuard).
                request_text: Some(request),
                ..AgentConfig::default()
            },
        };
        let report = agent.run(
            &session,
            &prompt,
            &ctx.now,
            RunOptions {
                cancel: ctx.cancel.clone(),
                ..Default::default()
            },
        )?;
        let _ = record_usage(ctx.db, &router, &ctx.now);
        if let StopReason::Cancelled(why) = &report.stop {
            return Err(Error::Cancelled(why.clone()));
        }
        let content = report
            .answer
            .clone()
            .unwrap_or_else(|| report.receipt());
        let out_id = WorkerOutputs::new(ctx.db).add(
            KIND,
            &format!("定时任务 {}", ctx.job.name),
            &content,
            &ctx.now,
        )?;
        let first: String = content.chars().take(120).collect();
        let mut summary = first.replace('\n', " ");
        if !report.approvals.is_empty() {
            summary.push_str(&format!(
                "（另有 {} 项动作待你审批）",
                report.approvals.len()
            ));
        }
        deliver(ctx.db, &self.attention, ctx.job, &summary, &out_id, &ctx.now)?;
        Ok(JobOutcome::Done { summary })
    }
}

/// Standing context of every unattended run. The last two sentences hold
/// for any recurring job and any tool: a rerun of one period converges on
/// the result of a single run instead of repeating its effects.
pub(crate) const SYSTEM_NOTE: &str = "你正在执行一个定时任务：用户不在场，你的回答会作为任务结果保存并按任务设置送达。不要向用户提问；不确定的事直接说明。超出授权范围的对外动作会进入审批队列，不要声称已经完成。同一任务可能按计划触发、补跑、重试，也可能被用户手动重跑；同一个计划周期内的重跑，结果应与只运行一次相同。动手前先根据本轮开头的运行记录和当前实际状态核对之前的运行已经做了什么：已经存在的产出不要再加一份，需要时更新；只有任务明确要求每次运行都新增时才重复添加。";

/// Runs of the job looked at to find the previous one.
const HISTORY: usize = 50;
/// Actions listed per operation; the rest are counted.
const MAX_ACTIONS: usize = 8;
/// Characters kept of each recorded proposal title.
const TITLE_CHARS: usize = 80;

/// One action of an operation, as the approval ledger recorded it. The
/// state is the shared reading of an approval and its ledger entry
/// ([`execution_record`]), which also reports an attempt the approval
/// never recorded; the title is what was proposed, kept as untrusted data.
pub(crate) struct LedgerAction {
    pub title: String,
    pub status: ApprovalStatus,
    pub record: ExecutionRecord,
}

/// The job's newest finished run before this one.
pub(crate) struct PreviousRun {
    pub run: JobRun,
    /// It carried out this run's own operation: an earlier attempt of the
    /// scheduled firing this run retries.
    pub same_operation: bool,
    /// Every action of its operation, oldest first. `None` when the
    /// run's operation was never recorded: nothing is inferred instead.
    pub actions: Option<Vec<LedgerAction>>,
}

/// What the scheduler and the approval ledger know about this run's
/// operation and the job's previous run. Read by persisted operation
/// identity (`JobContext::operation`, `JobRun::operation`), never by
/// dates, titles or parameters.
pub(crate) struct RunHistory {
    /// Actions already recorded under this run's operation when it
    /// continues one an earlier run began (a retry of a firing).
    pub continued: Option<Vec<LedgerAction>>,
    pub previous: Option<PreviousRun>,
    /// Other runs newer than `previous` (all of them when there is none)
    /// that have no end recorded: still running, or stopped and not yet
    /// reaped. Their outcome is unknown.
    pub unfinished: usize,
    /// Other runs newer than `previous` that were missed firings: they
    /// never ran.
    pub missed: usize,
    /// The runs looked at held no finished one although more may exist.
    pub truncated: bool,
}

pub(crate) fn run_history(ctx: &JobContext<'_>) -> hatch_core::Result<RunHistory> {
    let base = format!("scheduled:{}", ctx.job.name);
    let queue = ApprovalQueue::new(ctx.db);
    let ledger = |operation: &str| -> hatch_core::Result<Vec<LedgerAction>> {
        queue
            .for_origin(&hatch_core::ids::run_origin(&base, operation))?
            .into_iter()
            .map(|a| -> hatch_core::Result<LedgerAction> {
                Ok(LedgerAction {
                    record: execution_record(ctx.db, &a)?,
                    status: a.status,
                    title: a.title,
                })
            })
            .collect()
    };
    let operation = ctx.operation()?;
    let continued = if operation != ctx.run_id { Some(ledger(&operation)?) } else { None };
    let runs = JobStore::new(ctx.db).history(Some(&ctx.job.id), HISTORY)?;
    let others: Vec<&JobRun> = runs.iter().filter(|r| r.id != ctx.run_id).collect();
    let ended = others
        .iter()
        .position(|r| !matches!(r.status, RunStatus::Running | RunStatus::Missed));
    let newer = &others[..ended.unwrap_or(others.len())];
    let unfinished = newer.iter().filter(|r| r.status == RunStatus::Running).count();
    let missed = newer.len() - unfinished;
    let truncated = ended.is_none() && runs.len() >= HISTORY;
    let previous = match ended.map(|i| others[i]) {
        None => None,
        Some(run) => {
            let same_operation = run.operation() == Some(operation.as_str());
            let actions = match run.operation() {
                Some(_) if same_operation => Some(Vec::new()),
                Some(op) => Some(ledger(op)?),
                None => None,
            };
            Some(PreviousRun { run: run.clone(), same_operation, actions })
        }
    };
    Ok(RunHistory { continued, previous, unfinished, missed, truncated })
}

/// How this run started, what its own operation already did when it
/// continues one, and what the job's previous run did. Every state and
/// count is written here from the scheduler and the ledger; proposal
/// titles follow in an untrusted envelope, as quoted single-line strings,
/// so a title cannot add a line that reads as a fact. The previous run's
/// time is relative to this run's local day, so no second absolute date
/// stands beside this run's own anchor.
pub(crate) fn run_facts(
    trigger: Trigger,
    now: &hatch_core::time::Timestamp,
    tz: &chrono_tz::Tz,
    history: &RunHistory,
) -> String {
    let how = match trigger {
        Trigger::Scheduled => "按计划触发",
        Trigger::CatchUp => "补跑一次错过的计划触发",
        Trigger::Retry => "重试：同一次计划触发的上一轮没有正常结束",
        Trigger::Manual => "用户在计划之外手动运行",
    };
    let mut s = format!("运行记录（由调度器和审批台账记录）：本次{how}。");
    if let Some(actions) = &history.continued {
        s.push_str("本次延续同一次计划触发中之前已经开始的操作，");
        list_actions(&mut s, "这个操作", actions);
    }
    if history.unfinished > 0 {
        let when = if history.previous.is_some() { "在上一次已结束的运行之后，" } else { "" };
        s.push_str(&format!(
            "{when}本任务还有 {} 次运行没有结束记录（可能仍在进行，或进程中断后尚未回收），它们做过什么无法从运行记录确认；请以当前实际状态为准。",
            history.unfinished
        ));
    }
    let Some(previous) = &history.previous else {
        if history.truncated {
            s.push_str(&format!(
                "最近 {HISTORY} 条运行记录都是未结束的运行或错过的触发，更早的记录没有读取，无法确认之前的运行做过什么；请以当前实际状态为准。"
            ));
        } else if history.unfinished == 0 && history.missed > 0 {
            s.push_str("本任务此前只有错过的计划触发，没有实际运行过。");
        } else if history.unfinished == 0 {
            s.push_str("本任务此前没有运行记录。");
        }
        return s;
    };
    let run = &previous.run;
    let trigger = match run.trigger.as_str() {
        "scheduled" => "按计划触发",
        "catch_up" => "补跑",
        "retry" => "重试",
        "manual" => "手动运行",
        _ => "触发方式未知",
    };
    // A run ending normally says nothing about whether the task's goal was
    // met: approvals may be waiting, or the run may have stopped short.
    let status = match run.status {
        RunStatus::Ok => "运行正常结束",
        RunStatus::Skipped => "已跳过",
        RunStatus::Failed => "运行失败",
        RunStatus::Cancelled => "被中断",
        RunStatus::Running | RunStatus::Missed => "未结束",
    };
    s.push_str(&format!(
        "\n本任务上一次运行：{}（{trigger}，{status}）。",
        relative_local(&run.started_at, now, tz)
    ));
    match &previous.actions {
        _ if previous.same_operation => s.push_str("那次运行属于本次延续的同一个操作，动作见上。"),
        Some(actions) => list_actions(&mut s, "那次运行所属的操作", actions),
        None => s.push_str(
            "那次运行没有记录所属的操作，无法从审批台账确认它做过什么；请以当前实际状态为准。",
        ),
    }
    s
}

/// `whose` actions: their states numbered in order, then their titles
/// under the same numbers inside one untrusted envelope.
fn list_actions(s: &mut String, whose: &str, actions: &[LedgerAction]) {
    if actions.is_empty() {
        s.push_str(&format!("{whose}没有提出或执行任何需要审批台账记录的动作。"));
        return;
    }
    s.push_str(&format!("{whose}在审批台账中有 {} 项动作：", actions.len()));
    let shown = &actions[..actions.len().min(MAX_ACTIONS)];
    for (n, action) in shown.iter().enumerate() {
        s.push_str(&format!("\n{}. {}", n + 1, action_state(action)));
    }
    if actions.len() > MAX_ACTIONS {
        s.push_str(&format!("\n……另有 {} 项未列出", actions.len() - MAX_ACTIONS));
    }
    let titles: Vec<String> = shown
        .iter()
        .enumerate()
        .map(|(n, action)| format!("{}. {}", n + 1, quoted_title(&action.title)))
        .collect();
    s.push_str("\n各项的标题是当时提议内容的记录，按编号对应：\n");
    s.push_str(&hatch_core::trust::wrap_untrusted("approval_titles", &titles.join("\n")));
}

/// The recorded state of one action: whether it waits, did not run, ran
/// and reported success, or was attempted with an unknown result. An
/// attempt its approval never recorded is told as such, never as waiting.
fn action_state(action: &LedgerAction) -> &'static str {
    match action.record {
        ExecutionRecord::Settled(ActionEffect::Waiting) => match action.status {
            ApprovalStatus::Approved => "已批准，等待执行",
            _ => "待审批，尚未执行",
        },
        ExecutionRecord::Settled(ActionEffect::NotRun) => match action.status {
            ApprovalStatus::Rejected => "被拒绝，未执行",
            ApprovalStatus::Expired => "已过期，未执行",
            ApprovalStatus::Invalidated => "已作废，未执行",
            _ => "执行前失败，未执行",
        },
        ExecutionRecord::Settled(ActionEffect::Applied) => "已执行，执行方报告成功",
        ExecutionRecord::Settled(ActionEffect::Uncertain) => "曾尝试执行，结果不确定，需要核对实际状态",
        ExecutionRecord::Unrecorded(LedgerAttempt::Started) => {
            "已批准并已开始执行，结果未确认，需要核对实际状态"
        }
        ExecutionRecord::Unrecorded(LedgerAttempt::Succeeded) => {
            "执行方已报告成功，但审批状态没有同步，需要核对实际状态"
        }
        ExecutionRecord::Unrecorded(LedgerAttempt::ReportedError) => {
            "执行方报告了错误，副作用未确认，需要核对实际状态"
        }
    }
}

/// A proposal title as one quoted line: secrets redacted, control and
/// line-separator characters blanked, length capped, JSON-escaped.
fn quoted_title(title: &str) -> String {
    let line: String = hatch_core::secrets::redact(title)
        .chars()
        .map(|c| if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') { ' ' } else { c })
        .take(TITLE_CHARS)
        .collect();
    serde_json::to_string(&line).expect("a string serializes")
}

/// `今天 18:00`, `昨天 23:59`, `3 天前 09:00`: `at` against `now`'s
/// local day in `tz`.
fn relative_local(at: &hatch_core::time::Timestamp, now: &hatch_core::time::Timestamp, tz: &chrono_tz::Tz) -> String {
    use chrono::TimeZone;
    let local = |t: &hatch_core::time::Timestamp| tz.from_utc_datetime(&t.naive_utc());
    let (then, today) = (local(at), local(now));
    let day = match (today.date_naive() - then.date_naive()).num_days() {
        0 => "今天".to_string(),
        1 => "昨天".to_string(),
        n if n > 1 => format!("{n} 天前"),
        _ => "本次之后".to_string(),
    };
    format!("{day} {}", then.format("%H:%M"))
}

/// The conversation every run of the job shares: the one bound to the
/// job, so what its runs did is found again however many other
/// conversations exist. A job from before conversations were bound gets
/// its newest conversation titled for it; a job whose conversation is
/// gone gets a new one. Either way it is bound from then on.
fn job_session(ctx: &JobContext<'_>) -> hatch_core::Result<String> {
    let jobs = JobStore::new(ctx.db);
    let sessions = SessionStore::new(ctx.db);
    if let Some(bound) = jobs.conversation(&ctx.job.id)? {
        if sessions.exists(&bound)? {
            return Ok(bound);
        }
    }
    let title = format!("scheduled:{}", ctx.job.name);
    let session = match sessions.latest_with_title(&title, &ctx.now)? {
        Some(id) => id,
        None => sessions.create(&title, &ctx.now)?,
    };
    jobs.bind_conversation(&ctx.job.id, &session)?;
    Ok(session)
}

#[cfg(test)]
#[path = "../tests/unit/prompt_job.rs"]
mod tests;
