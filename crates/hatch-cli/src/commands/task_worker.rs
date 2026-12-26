//! The M1 durable task worker (M0 item 6, extended): runs a task's
//! steps on a database, so a client can exit mid-run and reconnect
//! later to read the same task, steps, and events from the cursor. A
//! crash leaves the partial record behind; a new worker instance over
//! the same database resumes from `resume_position`.
//!
//! M1 adds: an approval-gated step blocks the task (`Waiting` is for
//! budgets; `Blocked` is for approvals) instead of running ahead;
//! a model-call budget pauses the task with its completed steps still
//! readable; a cancel stops the worker at the next step boundary;
//! the worker dispatches on the task's kind (see `task_kinds`); and
//! `--live` runs the steps on a real model router.
//!
//! The meeting-brief task is the read-only cross-app brief — "明天开
//! 会前，把李婷最近邮件里的决定整理成简报" — as three steps:
//!
//! 1. `triage`: the triage workflow syncs the fixture mailbox into the
//!    mail repo and classifies it (script model: the eval oracle).
//! 2. `gather`: one Agent turn with a script model over the seeded
//!    repos (see `task_gather`); the `on_step_event` hook records the
//!    Decision before dispatch and each Result after it lands.
//! 3. `artifact`: the brief is written to `brief-v<n>.md` through the
//!    `fs_write` approval gate (see `task_steps::run_artifact`).
//!
//! Nothing is ever sent: the world has no mail that needs a reply.

use super::approval_service::ApprovalService;
use super::task_delegate::{report_child_if_delegated, run_join};
use super::task_driver::{preflight, Supplies};
use super::task_gaps;
use super::task_instruction;
use super::task_gather::run_gather;
use super::task_gmail::GmailRun;
use super::task_heartbeat::{interval, Heartbeat};
use super::task_invite::{run_invite, InviteSpec};
use super::task_kinds::{is_known_kind, DEFAULT_KIND};
use super::task_plan_runner::run_plan_task;
use super::task_react::run_react;
use super::task_routing::validate_mode_for_kind;
use super::task_run_failure::{settle_failed_run, wait_for_budget};
use super::task_run_params::RunParams;
use super::task_source::{check_change, leaves_server, of_run, record, recorded};
use super::task_steps::{run_artifact, run_triage, ArtifactResult};
use crate::app::App;
use hatch_connectors::mail::fixture::{FileOutbox, FixtureMailbox};
use hatch_connectors::{MailSender, MailSource};
use hatch_core::time::{now as now_now, parse_rfc3339, parse_tz, Timestamp};
use hatch_core::{CancelToken, Error, Result};
use hatch_eval::runner::seed_world;
use hatch_eval::World;
use hatch_llm::{CallCharge, LlmError, Router};
use hatch_policy::{ApprovalQueue, AttentionPolicy, Notifier, Priority};
use hatch_store::Db;
use hatch_tasks::{
    BlockedKind, EventLog, ExecStatus, Lease, StepSpec, TaskStatus, TaskStore, UnitCallSpec, UnitContext, UnitStore,
    DEFAULT_LEASE_TTL_SECS,
};
use hatch_workers::weekly_report::{self, WeeklyReportWorker};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// Tell the user about a task event (approval / completion / failure)
/// through the private notification channel (task 8). Best-effort: a
/// notification failure must never fail the task itself. `ref_id` names
/// the event, so a retried worker cannot notify twice about the same
/// approval, completion or failure.
#[allow(clippy::too_many_arguments)]
pub(crate) fn notify_task(
    db: &Db,
    task_id: &str,
    kind: &str,
    priority: Priority,
    text: &str,
    ref_id: &str,
    tz: chrono_tz::Tz,
    now: &Timestamp,
) {
    let _ = Notifier::new(db, AttentionPolicy { tz, ..Default::default() })
        .notify_for_task(task_id, kind, priority, text, ref_id, now);
}

/// Where a drill run pretends the worker died. `None` = run to completion.
/// The kill variants are constructed only by the recovery drills in
/// `task_drill` (`#[cfg(test)]`); production runs always use `None`.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KillPoint {
    #[default]
    None,
    /// Die right after the first model decision batch is recorded
    /// (mid-turn: the unit exists, its results do not yet).
    AfterDecision,
    /// Die after the gather turn returned, before its step is completed.
    AfterTurn,
    /// Die after the named step is completed (step + event committed).
    AfterStep(&'static str),
}

#[derive(Clone, Default)]
pub struct WorkerOpts {
    /// Resume this task instead of creating a new one.
    pub task_id: Option<String>,
    /// The kind of a task created by this run (default:
    /// `meeting-brief`); a resumed task always keeps its stored kind.
    pub kind: Option<String>,
    /// Lease TTL in seconds (default 300; drills use 1 to force expiry).
    pub lease_ttl_secs: u64,
    /// Clock for this run (default: the real wall clock — leases,
    /// events and approval TTLs are real-time). Drills override it
    /// with the world's `persona.now` so a 1-second lease is already
    /// stale on the second run.
    pub now_override: Option<Timestamp>,
    pub kill: KillPoint,
    /// The real model router. `None` = the run has no model: only a
    /// task whose driver is the offline script may still execute its
    /// model steps, everything else is held by `task_driver::preflight`.
    pub router: Option<Arc<Router>>,
    /// Why `router` is missing although models are configured; shown
    /// to the user when the task is held for a model.
    pub router_error: Option<String>,
    /// The app (config, senders, executors) for the worker's
    /// recovery path: when set, the worker settles decided-but-
    /// unexecuted approvals right after claiming the task, through
    /// the shared approval service. `None` skips the settle
    /// (drills that never decide an approval); `task run` always
    /// passes its own app.
    pub app: Option<Arc<App>>,
    /// Model-call budget for this run (`None` = the task's stored
    /// budget; 0 = unlimited).
    pub max_model_calls: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct WorkerReport {
    pub task_id: String,
    pub steps_done: usize,
    pub model_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub artifact: Option<PathBuf>,
    pub duration_ms: u64,
    pub steps_total: usize,
    /// The worker paused on an approval: the approval id it waits on.
    pub blocked: Option<String>,
    /// The worker paused because the model-call budget ran out.
    pub budget_stopped: bool,
    /// The task was cancelled while the worker was running.
    pub cancelled: bool,
    /// The task was paused by the user (task 5): the worker stopped
    /// at a step boundary and the task is already Blocked/paused.
    pub paused: bool,
}

/// The brief's durable steps: id, title, worker tool, and what the
/// step must produce (task 5 `expected`, shown in the planning list).
const STEPS: [(&str, &str, &str, &str); 3] = [
    (
        "triage",
        "分诊收件箱",
        "triage.run",
        "收件箱已分诊，待决策的邮件已列出",
    ),
    (
        "gather",
        "查日程与邮件，组装简报",
        "agent.turn",
        "简报内容已组装，引用来源完整",
    ),
    (
        "artifact",
        "写简报文件",
        "artifact.write",
        "简报文件已写入，可供交付",
    ),
];

/// What one kind's runner produced. The caller (`run_worker`) owns
/// the task-level transition (finish / block / wait), so every kind
/// reports its outcome in the same shape.
#[derive(Clone, Debug, Default)]
pub struct RunnerOutcome {
    pub model_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Paused on an approval: the approval id it waits on.
    pub blocked: Option<String>,
    /// What the task waits on (task 7): `None` keeps the old
    /// behaviour (an approval); `Children` / `Verification` are the
    /// join's waits. The core blocks with this kind.
    pub blocked_kind: Option<BlockedKind>,
    /// The step the worker is waiting on (the plan, or the step that
    /// queued the approval); recorded on the event.
    pub blocked_step: Option<String>,
    /// Paused because the model-call budget ran out.
    pub budget_stopped: bool,
    /// The task was cancelled while the runner was running.
    pub cancelled: bool,
    /// The task was paused by the user (task 5): the runner stopped
    /// at a step boundary and claimed nothing after the pause.
    pub paused: bool,
}

/// What varies between a fixture run and a real-account run.
pub(crate) struct RunInput {
    /// Task title override; None derives it from the world (fixture).
    pub title: Option<String>,
    /// Instruction for this run; None keeps what the task records.
    pub prompt: Option<String>,
    /// Invite spec override; None derives it from the world.
    pub invite_spec: Option<InviteSpec>,
    /// Mail sender override for the invite and plan kinds; None
    /// builds a FileOutbox in the task's output dir (fixture).
    pub invite_sender: Option<Arc<dyn MailSender>>,
    /// Invite plan includes the read-calendar step (fixture only;
    /// a Gmail-only pilot has no calendar).
    pub with_calendar: bool,
    /// Invite plan includes the calendar-create step: the event is
    /// created under its own approval and its id is the step's
    /// receipt evidence. Off by default; the API/CLI invite request
    /// turns it on.
    pub create_event: bool,
    /// Which calendar the create-event step targets: `local` (the
    /// local store, default) or `google` (the real Google Calendar,
    /// primary). Only read when `create_event` is on.
    pub calendar: String,
    /// Mail source recorded on the task (`fixture` / `gmail`): an
    /// approval bound to the task executes with this source's sender.
    pub source: &'static str,
    /// The Gmail run behind this input: its scope is recorded with the
    /// task, so a retry or a resume reads the same mail.
    pub gmail: Option<GmailRun>,
}

impl Default for RunInput {
    fn default() -> Self {
        RunInput {
            title: None,
            prompt: None,
            invite_spec: None,
            invite_sender: None,
            with_calendar: true,
            create_event: false,
            calendar: "local".into(),
            source: "fixture",
            gmail: None,
        }
    }
}

/// Run (or resume) the task for one eval world, dispatching on the
/// task's kind. Returns the report on completion, on a pause (blocked
/// / budget / cancelled — the task already holds the pause), and on a
/// step failure that the worker itself recorded as a task failure;
/// returns `Err` when killed (drill) or when the task cannot be
/// claimed — the task keeps its partial record, and a later call with
/// the same `task_id` (or a fresh claim after the lease expires)
/// resumes it. See `run_worker_core`.
pub fn run_worker(
    db: &Arc<Db>,
    world_dir: &Path,
    out_dir: &Path,
    opts: WorkerOpts,
) -> Result<WorkerReport> {
    let world = World::load(world_dir)?;
    let mut source = FixtureMailbox::new(&world.persona.email, world.mailbox.clone());
    run_worker_core(
        db,
        &world,
        Some(world_dir),
        out_dir,
        opts,
        &mut source,
        RunInput::default(),
    )
}

/// The shared core: claim, dispatch on kind, finish/block/wait. The
/// fixture entry loads the world and builds its mailbox; a
/// real-account entry constructs both and passes them in, so the
/// triage workflow, the gather turn and the approval gates run
/// unchanged — including desensitization, which is built from the
/// database contents, not from the mail's origin.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_worker_core(
    db: &Arc<Db>,
    world: &World,
    world_dir: Option<&Path>,
    out_dir: &Path,
    opts: WorkerOpts,
    source: &mut dyn MailSource,
    input: RunInput,
) -> Result<WorkerReport> {
    let (kill, fixed_clock) = (opts.kill, opts.now_override);
    let router = opts.router.clone();
    let calls = || router.as_ref().map_or(0, |r| r.totals().calls);
    let calls_before = calls();
    let mut claimed = None;
    let result = run_claimed(
        db, world, world_dir, out_dir, opts, source, input, &mut claimed,
    );
    // A drill's kill simulates a crash, which by definition settles
    // nothing.
    if let (Some(c), KillPoint::None) = (&claimed, kill) {
        let ended = fixed_clock.unwrap_or_else(now_now);
        // A run that ended in an error leaves no owner behind: settle
        // the task now, with the real reason.
        if let Err(e) = &result {
            let waits_for_budget = settle_failed_run(db, &c.task_id, &c.lease, e, &c.tz, &ended);
            // Running out of calls is a pause, like at a step boundary.
            if waits_for_budget && matches!(e, Error::Model(m) if m.starts_with("Budget")) {
                let mut report = finished_report(db, &c.task_id, c.started)?;
                report.model_calls = calls().saturating_sub(calls_before);
                report.budget_stopped = true;
                return Ok(report);
            }
            // Cancelled or paused by the user while a step was at work: it
            // made no further model call. The same as at a step boundary.
            if matches!(e, Error::Cancelled(_)) {
                let store = TaskStore::new(db);
                let cancelled = is_cancelled(&store, &c.task_id)?;
                let paused = is_paused(&store, &c.task_id)?;
                if cancelled || paused {
                    let mut report = finished_report(db, &c.task_id, c.started)?;
                    report.model_calls = calls().saturating_sub(calls_before);
                    (report.cancelled, report.paused) = (cancelled, paused);
                    return Ok(report);
                }
            }
        }
    }
    result
}

/// What a run holds once it claimed its task.
struct Claimed {
    task_id: String,
    lease: Lease,
    tz: chrono_tz::Tz,
    started: Instant,
}

/// Puts every model call of the run on the task's record before it is made.
fn charge_to(
    db: &Arc<Db>,
    task_id: &str,
    lease: &Lease,
    fixed_clock: Option<Timestamp>,
) -> CallCharge {
    let (db, task_id, lease) = (Arc::clone(db), task_id.to_string(), lease.clone());
    Arc::new(move || {
        let now = fixed_clock.unwrap_or_else(now_now);
        match UnitStore::new(&db).reserve_model_call(&task_id, &lease, &now) {
            Ok(true) => Ok(()),
            Ok(false) => Err(LlmError::budget("任务的模型调用预算已用完")),
            Err(Error::Cancelled(why)) => Err(LlmError::cancelled(why)),
            Err(e) => Err(LlmError::transient(format!("模型调用没有记到任务上，未发出：{e}"))),
        }
    })
}

/// The body of [`run_worker_core`]; `claimed` is filled as soon as the
/// task is claimed, so an error after that point can be settled.
#[allow(clippy::too_many_arguments)]
fn run_claimed(
    db: &Arc<Db>,
    world: &World,
    world_dir: Option<&Path>,
    out_dir: &Path,
    opts: WorkerOpts,
    source: &mut dyn MailSource,
    input: RunInput,
    claimed: &mut Option<Claimed>,
) -> Result<WorkerReport> {
    let started = Instant::now();
    let db_ref: &Db = db;
    // Two clocks (M1): the runtime clock is real time — leases,
    // events and approval TTLs are only meaningful in it — while the
    // fixture clock (`persona.now`) anchors the world's own date
    // arithmetic (tomorrow's meeting). A worker that stamped approvals
    // with the fixture's frozen 2026-11-03 would hand the human
    // approvals that are already expired in real time.
    // Drills pass `now_override` = the world's now, so the two clocks
    // coincide there and nothing changes for them.
    let world_now = parse_rfc3339(&world.persona.now)?;
    let now = match opts.now_override {
        Some(t) => t,
        None => now_now(),
    };
    let tz = parse_tz(&world.persona.timezone)?;
    let store = TaskStore::new(db_ref);
    let units = UnitStore::new(db_ref);
    let log = EventLog::new(db_ref);

    let run_as = of_run(input.source, world_dir, &world.persona.email);

    // Claim — one transition per status, never the M0 catch-all
    // reclaim (a Blocked task is not running, so `reclaim` refused
    // it; a Failed/Cancelled task is never resumed).
    let (task_id, lease) = match &opts.task_id {
        Some(id) => {
            let task = store
                .get(id)?
                .ok_or_else(|| Error::NotFound(format!("task {id} 不存在")))?;
            if !task.status.is_terminal() {
                let params = RunParams::load(db_ref, id)?;
                check_change(db_ref, &task, params.as_ref(), &run_as, &now)?;
            }
            match task.status {
                TaskStatus::Done => return finished_report(db_ref, id, started),
                TaskStatus::Queued => {
                    let t = store.start(id, "worker", ttl(&opts), &now)?;
                    (id.clone(), t.lease().unwrap())
                }
                TaskStatus::Blocked => {
                    let t = store.unblock(id, "worker", ttl(&opts), &now)?;
                    (id.clone(), t.lease().unwrap())
                }
                TaskStatus::Waiting => {
                    let t = store.retry(id, "worker", ttl(&opts), &now)?;
                    (id.clone(), t.lease().unwrap())
                }
                TaskStatus::Running => {
                    let t = store.reclaim(id, "worker", ttl(&opts), &now)?;
                    (id.clone(), t.lease().unwrap())
                }
                TaskStatus::Failed | TaskStatus::Cancelled => {
                    return Err(Error::Invalid(format!(
                        "task {} 已{}，不能继续执行",
                        id,
                        task.status.as_str()
                    )));
                }
            }
        }
        None => {
            // Task 9: creating a fresh task is the new-task entry;
            // resuming an existing task (--task) never passes here
            // and is never blocked by the flag.
            hatch_release::flags::ensure_new_task_entry(db_ref)?;
            let kind = opts.kind.clone().unwrap_or_else(|| DEFAULT_KIND.into());
            if !is_known_kind(&kind) {
                return Err(Error::Invalid(format!(
                    "未知任务 kind {kind}（已知 kind：{}）",
                    super::task_kinds::KNOWN_KINDS.join("、")
                )));
            }
            let title = match &input.title {
                Some(t) => t.clone(),
                None => {
                    let event_title = world
                        .expectations
                        .brief
                        .as_ref()
                        .map(|b| b.event_title.as_str())
                        .unwrap_or("明天会议");
                    match kind.as_str() {
                        "meeting-invite" => format!("邀请：{event_title}"),
                        "weekly-report" => {
                            format!("周报 {}", weekly_report::week_id(&world_now, &tz))
                        }
                        _ => format!("简报：{event_title}"),
                    }
                }
            };
            let task = store.create(&kind, &title, "worker", "", 3, None, &now)?;
            // M2: record the mail source on the fresh task, so an
            // approval bound to it later executes with the right
            // sender (a Gmail invite must really send, not land in
            // the fixture outbox).
            store.set_source(&task.id, input.source, &now)?;
            let claimed = store.start(&task.id, "worker", ttl(&opts), &now)?;
            (task.id, claimed.lease().unwrap())
        }
    };
    *claimed = Some(Claimed {
        task_id: task_id.clone(),
        lease: lease.clone(),
        tz,
        started,
    });
    // Alive for as long as this run is. A drill's fixed clock has no
    // real time to beat with.
    let _heartbeat = opts.now_override.is_none().then(|| {
        let stale_after = opts.app.as_ref().map_or(DEFAULT_LEASE_TTL_SECS, |a| {
            a.config.tasks.watchdog_stale_after_secs
        });
        Heartbeat::start(db, &task_id, &lease, interval(ttl(&opts), stale_after))
    });
    // This run's budget override (the claiming worker owns the lease,
    // so it may raise the budget it was resumed with).
    if let Some(b) = opts.max_model_calls {
        store.set_budget_leased(&task_id, &lease, b, &now)?;
        // The resident worker applies the stored parameters' budget on its
        // next run: it must be this one, not the one it replaced.
        if let Some(mut p) = RunParams::load(db_ref, &task_id)?.filter(|p| p.max_model_calls != b) {
            p.max_model_calls = b;
            p.update(db_ref, &task_id, &now)?;
        }
    }
    let task = store
        .get(&task_id)?
        .ok_or_else(|| Error::NotFound(format!("task {task_id} 不存在")))?;
    // P1 (routing): when the task was submitted with a mode, the
    // runtime validates it against the task's kind before any step
    // executes — a mismatch blocks the task with a reason instead of
    // running the wrong shape. Tasks created before P1 have no
    // params row and skip validation. The loaded params are kept
    // for the ReAct runner's caps below.
    let params = RunParams::load(db_ref, &task_id)?;
    if let Some(p) = &params {
        if !p.mode.is_empty() {
            if let Err(e) = validate_mode_for_kind(&task.kind, &p.mode) {
                let _ = store.block(&task_id, Some(&lease), BlockedKind::MissingInfo, &e.to_string(), &now);
                return Err(Error::Invalid(e.to_string()));
            }
        }
    }
    // The budget holds for every attempt this run makes, not only for its
    // steps: a tool loop, a retry or a grader stops at the task's last call.
    // Each is recorded before it is made, so a crash gives none back.
    let _cap = match &opts.router {
        Some(router) => {
            let left = match task.max_model_calls {
                0 => None,
                max => Some(max.saturating_sub(units.total_model_calls(&task_id)?)),
            };
            Some(router.charge_calls(left, charge_to(db, &task_id, &lease, opts.now_override)))
        }
        None => None,
    };
    // T02: no model, no mail source or no confirmed driver holds the
    // task with a reason, before any step runs.
    let have = Supplies {
        router: opts.router.is_some(),
        router_error: opts.router_error.as_deref(),
        fixture_world: world_dir.is_some(),
        real_mail: input.source == "gmail",
    };
    if let Some(hold) = preflight(db_ref, &task, params.as_ref(), have)? {
        let _ = log.append_event(&task_id, &lease, "run_held", "", &hold.reason, &now);
        store.block(&task_id, Some(&lease), hold.kind, &hold.reason, &now)?;
        notify_task(
            db_ref,
            &task_id,
            "held",
            Priority::High,
            &format!("任务《{}》未能开始：{}", task.title, hold.reason),
            // Per run: being held again after a resume is news again.
            &format!("task:{task_id}:held:{}", lease.generation),
            tz,
            &now,
        );
        let mut report = finished_report(db_ref, &task_id, started)?;
        report.blocked = Some(hold.reason);
        return Ok(report);
    }
    // The run is going ahead: record where it works before any approval
    // can be bound to the task. A held run records nothing, so the user
    // can still name the source.
    let leaves_server = leaves_server(recorded(&task, params.as_ref()).as_ref(), &run_as);
    let params = record(
        db_ref, &task, params, &run_as, world, world_dir, input.gmail.as_ref(), out_dir, &now,
    )?;
    if leaves_server {
        let note = "任务改在夹具世界上运行：之后的邮件只写入本机 outbox，不会真正发出";
        eprintln!("提示：task {task_id} {note}");
        let _ = log.append_event(&task_id, &lease, "source_changed", "", note, &now);
    }
    let _ = log.append_event(&task_id, &lease, "task_started", "", "任务开始", &now);
    seed_world(db_ref, world, &now)?;

    // An approval past its deadline ends here, on the record: the
    // runners read the stored status, and one still stored as pending
    // would be waited on forever. A drill's fixed clock expires nothing.
    if opts.now_override.is_none() {
        ApprovalQueue::new(db_ref).expire_due(&now)?;
    }

    // P0 (approval unification): settle decided-but-unexecuted
    // approvals before dispatching any step. A decision persisted
    // before a crash (decide done, execute never run) would
    // otherwise leave the task waiting forever — the waiting step
    // treats an approved approval as still waiting. The settle runs
    // through the shared service, so the version check, the
    // cancellation guard and the Gmail sender selection apply here
    // exactly as they do on the CLI and HTTP paths. One event per
    // settled approval keeps the recovery visible in the task log.
    if let Some(app) = &opts.app {
        for (approval_id, outcome) in
            ApprovalService::new(app).settle_task_approved(&task_id, &now)?
        {
            let _ = log.append_event(
                &task_id,
                &lease,
                "approval_settled",
                &approval_id,
                &format!(
                    "恢复执行已批准的审批 {}：{}（{}）",
                    approval_id,
                    outcome.outcome_str(),
                    outcome.detail()
                ),
                &now,
            );
        }
    }

    let outcome = match task.kind.as_str() {
        "meeting-brief" => run_brief(
            db,
            world_dir,
            world,
            out_dir,
            &task_id,
            &lease,
            &now,
            &world_now,
            &tz,
            &opts,
            task.max_model_calls,
            source,
            task_instruction::of_brief(
                db_ref,
                &task_id,
                input.prompt.as_deref().or(params.as_ref().and_then(|p| p.prompt.as_deref())),
                input.source,
            )?,
        )?,
        "meeting-invite" => {
            let spec = match &input.invite_spec {
                Some(s) => Some(s.clone()),
                // A fixture world rebuilds its spec from its own
                // expectations; a real-account world has none, so a
                // resume (no spec passed) resolves it from the plan.
                None => InviteSpec::from_world(world, &world_now, &tz).ok(),
            };
            let simulated = input.invite_sender.is_none();
            let sender = match &input.invite_sender {
                Some(s) => Arc::clone(s),
                None => {
                    Arc::new(FileOutbox::new(out_dir, &world.persona.email)?) as Arc<dyn MailSender>
                }
            };
            run_invite(
                db,
                world,
                out_dir,
                &task_id,
                &lease,
                &now,
                &tz,
                source,
                spec.as_ref(),
                sender,
                &world.persona.email,
                input.with_calendar,
                input.create_event,
                input.calendar.as_str(),
                simulated,
            )?
        }
        "delegate-join" => run_join(db_ref, &task_id, &lease, &now)?,
        "react" => run_react(
            db,
            world,
            out_dir,
            &task_id,
            &lease,
            &now,
            &tz,
            &opts,
            task.max_model_calls,
            params.as_ref(),
        )?,
        "plan" => {
            // Same sender resolution as the invite kind: an injected
            // real-account sender, else a FileOutbox in the output
            // dir (fixture runs never send for real).
            let sender = match &input.invite_sender {
                Some(s) => Arc::clone(s),
                None => {
                    Arc::new(FileOutbox::new(out_dir, &world.persona.email)?) as Arc<dyn MailSender>
                }
            };
            run_plan_task(
                db,
                world,
                out_dir,
                &task_id,
                &lease,
                &now,
                &tz,
                opts.router.as_deref(),
                sender,
            )?
        }
        "weekly-report" => run_weekly_report(
            db,
            world_dir,
            world,
            out_dir,
            &task_id,
            &lease,
            &now,
            &world_now,
            &tz,
            &opts,
            task.max_model_calls,
            source,
        )?,
        _ => {
            return Err(Error::Invalid(format!(
                "任务 kind {} 尚未接入 worker（已知 kind：{}）",
                task.kind,
                super::task_kinds::KNOWN_KINDS.join("、")
            )));
        }
    };
    let mut report = finished_report(db_ref, &task_id, started)?.with_usage(
        outcome.model_calls,
        outcome.prompt_tokens,
        outcome.completion_tokens,
    );
    report.blocked = outcome.blocked.clone();
    report.budget_stopped = outcome.budget_stopped;
    report.cancelled = outcome.cancelled;
    report.paused = outcome.paused;
    if outcome.cancelled {
        // The task is already Cancelled; nothing left to transition.
        return Ok(report);
    }
    if outcome.paused || is_paused(&store, &task_id)? {
        // The user paused the task — either the runner stopped at a
        // boundary, or the pause landed after its last check (e.g.
        // mid-`run_plan`). The task is already Blocked/paused, so
        // nothing is left to transition — and `finish` must not run
        // on it. A resume re-reads the ledger from the breakpoint.
        report.paused = true;
        return Ok(report);
    }
    if let Some(reason) = &outcome.blocked {
        // The event goes first: once the task is Blocked the
        // lease-guarded event append refuses.
        let kind = outcome.blocked_kind.unwrap_or(BlockedKind::Approval);
        let event_kind = match kind {
            BlockedKind::Children => "waiting_children",
            BlockedKind::Verification => "waiting_verification",
            _ => "approval_requested",
        };
        let _ = log.append_event(
            &task_id,
            &lease,
            event_kind,
            outcome.blocked_step.as_deref().unwrap_or(""),
            reason,
            &now,
        );
        // A runner may already have settled the task itself: task 6's
        // failure routing waits a transient failure or blocks a
        // needs-human one inside `route_stopped_on_failure`, and only
        // then reports it as blocked. Blocking a settled task would
        // fail on its status, so the transition happens only while
        // the task is still running (the usual approval wait).
        let settled = store
            .get(&task_id)?
            .map(|t| t.status != TaskStatus::Running)
            .unwrap_or(false);
        if !settled {
            store.block(&task_id, Some(&lease), kind, reason, &now)?;
            if matches!(kind, BlockedKind::Approval) {
                notify_task(
                    db_ref,
                    &task_id,
                    "approval",
                    Priority::High,
                    &format!("任务《{}》等待你的审批：{reason}", task.title),
                    &format!("task:{task_id}:approval:{reason}"),
                    tz,
                    &now,
                );
            }
        }
        return Ok(report);
    }
    if outcome.budget_stopped {
        let used = units.total_model_calls(&task_id)?;
        let note = format!("已用 {used} 次模型调用，超出预算 {}", task.max_model_calls);
        let _ = log.append_event(&task_id, &lease, "budget_exceeded", "", &note, &now);
        wait_for_budget(db_ref, &task, &lease, &note, &tz, &now)?;
        return Ok(report);
    }
    let gaps = task_gaps::of_task(db_ref, &task_id)?;
    store.finish(&task_id, Some(&lease), &now)?;
    let done = if gaps.is_empty() {
        format!("任务《{}》已完成", task.title)
    } else {
        format!("任务《{}》已完成，但结果不完整：{}", task.title, gaps.join("；"))
    };
    notify_task(
        db_ref,
        &task_id,
        "completed",
        Priority::Normal,
        &done,
        &format!("task:{task_id}:completed"),
        tz,
        &now,
    );
    let _ = log.append_event(&task_id, &lease, "task_done", "", "任务完成", &now);
    // A finished child reports its structured result and wakes its
    // parent (task 7). Best-effort: the task is already done.
    let _ = report_child_if_delegated(db_ref, &task_id, &now);
    Ok(report)
}

/// The weekly-report runner (task 8, third first scenario): three
/// steps, mirroring the meeting brief — `triage` syncs the mailbox so
/// the week's mail is actually in the database, `gather` assembles the
/// week's facts into Markdown by code, `artifact` writes it to
/// `weekly-report-v<n>.md` through the `fs_write` approval gate. No
/// model call is needed: the report is complete without a summary, so
/// a script-model run costs nothing. `world_now` is the fixture clock
/// for the week's windows; `now` is the runtime clock for ledger stamps.
const WEEKLY_STEPS: [(&str, &str, &str, &str); 3] = [
    (
        "triage",
        "分诊收件箱",
        "triage.run",
        "收件箱已分诊，待决策的邮件已列出",
    ),
    (
        "gather",
        "汇总本周邮件、日程与完成任务",
        "agent.turn",
        "周报内容已组装，引用来源完整",
    ),
    ("artifact", "写出周报文件", "fs_write", "周报已写入文件"),
];

#[allow(clippy::too_many_arguments)]
fn run_weekly_report(
    db: &Arc<Db>,
    world_dir: Option<&Path>,
    world: &World,
    out_dir: &Path,
    task_id: &str,
    lease: &hatch_tasks::Lease,
    now: &Timestamp,
    world_now: &Timestamp,
    tz: &chrono_tz::Tz,
    opts: &WorkerOpts,
    budget: u64,
    source: &mut dyn MailSource,
) -> Result<RunnerOutcome> {
    let db_ref: &Db = db;
    let store = TaskStore::new(db_ref);
    let units = UnitStore::new(db_ref);
    let log = EventLog::new(db_ref);
    let steps: Vec<StepSpec> = WEEKLY_STEPS
        .iter()
        .map(|(id, title, tool, expected)| StepSpec {
            step_id: id.to_string(),
            title: title.to_string(),
            tool: tool.to_string(),
            arguments: match world_dir {
                Some(d) => json!({"world": d.to_string_lossy()}),
                None => json!({"source": "gmail"}),
            },
            expected: expected.to_string(),
        })
        .collect();
    units.ensure_steps(task_id, lease, &steps, now)?;

    let mut outcome = RunnerOutcome::default();
    for step in units.list_steps(task_id)? {
        if step.status == ExecStatus::Done {
            continue;
        }
        // Step boundary: cancel stops the run; a spent budget pauses
        // it (the completed steps stay readable).
        if is_cancelled(&store, task_id)? {
            outcome.cancelled = true;
            return Ok(outcome);
        }
        if is_paused(&store, task_id)? {
            outcome.paused = true;
            return Ok(outcome);
        }
        // Only a step that calls a model needs budget left.
        if step.step_id == "triage" && budget > 0 && units.total_model_calls(task_id)? >= budget {
            outcome.budget_stopped = true;
            return Ok(outcome);
        }
        store.heartbeat(task_id, lease, now)?;
        let _ = log.append_event(
            task_id,
            lease,
            "step_started",
            &step.step_id,
            &step.title,
            now,
        );
        units.start_step(task_id, lease, &step.step_id, now)?;
        match step.step_id.as_str() {
            "triage" => {
                let unit = units.begin_unit(
                    task_id,
                    lease,
                    "triage",
                    &[UnitCallSpec {
                        id: "triage.run".into(),
                        tool: "triage.run".into(),
                        arguments: json!({}),
                    }],
                    &UnitContext::default(),
                    now,
                )?;
                let r = run_triage(
                    db_ref,
                    world,
                    source,
                    now,
                    tz,
                    out_dir,
                    opts.router.as_deref(),
                )?;
                triage_finished(&r)?;
                outcome.model_calls += r.model_calls;
                outcome.prompt_tokens += r.prompt_tokens;
                outcome.completion_tokens += r.completion_tokens;
                let summary = format!(
                    "分诊完成：处理 {} 封，模型调用 {}",
                    r.processed, r.model_calls
                );
                task_gaps::record(db_ref, task_id, lease, "triage", &r.gaps(), now)?;
                let _ = units.record_result(
                    task_id,
                    lease,
                    unit.unit_seq,
                    "triage.run",
                    "triage.run",
                    &summary,
                    "system",
                    now,
                );
                let _ = units.finish_unit(
                    task_id,
                    lease,
                    unit.unit_seq,
                    ExecStatus::Done,
                    r.model_calls,
                    1,
                    now,
                );
                units.complete_step(task_id, lease, "triage", ExecStatus::Done, &summary, now)?;
            }
            "gather" => {
                let worker = WeeklyReportWorker {
                    router: None,
                    attention: AttentionPolicy {
                        tz: *tz,
                        ..Default::default()
                    },
                    user_name: world.persona.name.clone(),
                    mail_configured: true,
                };
                let generated = worker.generate(db_ref, world_now, tz, &CancelToken::new())?;
                let content =
                    task_gaps::append_to(generated.content, &task_gaps::of_task(db_ref, task_id)?);
                units.complete_step(
                    task_id,
                    lease,
                    "gather",
                    ExecStatus::Done,
                    &content,
                    now,
                )?;
            }
            "artifact" => {
                match run_artifact(
                    db_ref,
                    task_id,
                    lease,
                    &units,
                    out_dir,
                    now,
                    tz,
                    &world.persona.email,
                    &world.persona.name,
                    "weekly-report-v",
                )? {
                    ArtifactResult::Done(path) => {
                        units.complete_step(
                            task_id,
                            lease,
                            "artifact",
                            ExecStatus::Done,
                            &format!("周报已写入 {}", path.display()),
                            now,
                        )?;
                    }
                    ArtifactResult::AwaitingApproval(id) => {
                        outcome.blocked = Some(format!(
                            "等待审批 {id}：周报写入需人工批准，批准后重新运行任务继续"
                        ));
                        outcome.blocked_step = Some("artifact".into());
                        return Ok(outcome);
                    }
                    ArtifactResult::Dead(reason) => {
                        units.complete_step(
                            task_id,
                            lease,
                            "artifact",
                            ExecStatus::Failed,
                            &reason,
                            now,
                        )?;
                        // The step failed terminally; fail the task
                        // with the same note instead of leaving it
                        // Running — and surface the failure.
                        let _ = store.fail(task_id, Some(lease), &reason, now);
                        let title = store
                            .get(task_id)
                            .ok()
                            .flatten()
                            .map(|t| t.title)
                            .unwrap_or_else(|| task_id.to_string());
                        notify_task(
                            db_ref,
                            task_id,
                            "failed",
                            Priority::High,
                            &format!("任务《{title}》失败：{reason}"),
                            &format!("task:{task_id}:failed:{reason}"),
                            *tz,
                            now,
                        );
                        // A failed child reports its result (with the
                        // failure kind) and wakes its parent (task 7).
                        let _ = report_child_if_delegated(db_ref, task_id, now);
                        return Err(Error::Invalid(reason));
                    }
                }
            }
            _ => {}
        }
        // A cancel that landed mid-step stops the run before the
        // next step starts (the step that just ran stays recorded).
        if is_cancelled(&store, task_id)? {
            outcome.cancelled = true;
            return Ok(outcome);
        }
    }
    Ok(outcome)
}

/// The meeting-brief runner: the three M0 steps over the world.
/// `world_now` is the fixture clock (the world's `persona.now`),
/// used only for the fixture's own date arithmetic (the gather
/// script model's calendar window); everything else runs on `now`.
#[allow(clippy::too_many_arguments)]
fn run_brief(
    db: &Arc<Db>,
    world_dir: Option<&Path>,
    world: &World,
    out_dir: &Path,
    task_id: &str,
    lease: &hatch_tasks::Lease,
    now: &Timestamp,
    world_now: &Timestamp,
    tz: &chrono_tz::Tz,
    opts: &WorkerOpts,
    budget: u64,
    source: &mut dyn MailSource,
    gather_prompt: Option<String>,
) -> Result<RunnerOutcome> {
    let db_ref: &Db = db;
    let db_arc = Arc::clone(db);
    let store = TaskStore::new(db_ref);
    let units = UnitStore::new(db_ref);
    let log = EventLog::new(db_ref);
    let steps: Vec<StepSpec> = STEPS
        .iter()
        .map(|(id, title, tool, expected)| StepSpec {
            step_id: id.to_string(),
            title: title.to_string(),
            tool: tool.to_string(),
            arguments: match world_dir {
                Some(d) => json!({"world": d.to_string_lossy()}),
                None => json!({"source": "gmail"}),
            },
            expected: expected.to_string(),
        })
        .collect();
    units.ensure_steps(task_id, lease, &steps, now)?;

    let mut outcome = RunnerOutcome::default();
    for step in units.list_steps(task_id)? {
        if step.status == ExecStatus::Done {
            continue;
        }
        // Step boundary: cancel stops the run; a spent budget pauses
        // it (the completed steps stay readable).
        if is_cancelled(&store, task_id)? {
            outcome.cancelled = true;
            return Ok(outcome);
        }
        // A user pause stops the run the same way, before the next
        // step is claimed (task 5); the task is already Blocked, so
        // no transition is needed here.
        if is_paused(&store, task_id)? {
            outcome.paused = true;
            return Ok(outcome);
        }
        // Only a step that calls a model needs budget left.
        if step.step_id != "artifact" && budget > 0 && units.total_model_calls(task_id)? >= budget {
            outcome.budget_stopped = true;
            return Ok(outcome);
        }
        store.heartbeat(task_id, lease, now)?;
        let _ = log.append_event(
            task_id,
            lease,
            "step_started",
            &step.step_id,
            &step.title,
            now,
        );
        units.start_step(task_id, lease, &step.step_id, now)?;
        match step.step_id.as_str() {
            "triage" => {
                let unit = units.begin_unit(
                    task_id,
                    lease,
                    "triage",
                    &[UnitCallSpec {
                        id: "triage.run".into(),
                        tool: "triage.run".into(),
                        arguments: json!({}),
                    }],
                    &UnitContext::default(),
                    now,
                )?;
                let r = run_triage(
                    db_ref,
                    world,
                    source,
                    now,
                    tz,
                    out_dir,
                    opts.router.as_deref(),
                )?;
                triage_finished(&r)?;
                outcome.model_calls += r.model_calls;
                outcome.prompt_tokens += r.prompt_tokens;
                outcome.completion_tokens += r.completion_tokens;
                let summary = format!(
                    "分诊完成：处理 {} 封，模型调用 {}",
                    r.processed, r.model_calls
                );
                task_gaps::record(db_ref, task_id, lease, "triage", &r.gaps(), now)?;
                let _ = units.record_result(
                    task_id,
                    lease,
                    unit.unit_seq,
                    "triage.run",
                    "triage.run",
                    &summary,
                    "system",
                    now,
                );
                let _ = units.finish_unit(
                    task_id,
                    lease,
                    unit.unit_seq,
                    ExecStatus::Done,
                    r.model_calls,
                    1,
                    now,
                );
                units.complete_step(task_id, lease, "triage", ExecStatus::Done, &summary, now)?;
            }
            "gather" => {
                let (answer, calls, prompt, completion) = run_gather(
                    &db_arc,
                    world,
                    task_id,
                    lease,
                    now,
                    world_now,
                    tz,
                    opts.kill,
                    opts.router.as_deref(),
                    gather_prompt.as_deref(),
                )?;
                outcome.model_calls += calls;
                outcome.prompt_tokens += prompt;
                outcome.completion_tokens += completion;
                if matches!(opts.kill, KillPoint::AfterTurn) {
                    return Err(Error::Invalid(
                        "drill: worker terminated after gather turn".into(),
                    ));
                }
                let answer = task_gaps::append_to(answer, &task_gaps::of_task(db_ref, task_id)?);
                units.complete_step(task_id, lease, "gather", ExecStatus::Done, &answer, now)?;
            }
            "artifact" => {
                match run_artifact(
                    db_ref,
                    task_id,
                    lease,
                    &units,
                    out_dir,
                    now,
                    tz,
                    &world.persona.email,
                    &world.persona.name,
                    "brief-v",
                )? {
                    ArtifactResult::Done(path) => {
                        units.complete_step(
                            task_id,
                            lease,
                            "artifact",
                            ExecStatus::Done,
                            &format!("简报已写入 {}", path.display()),
                            now,
                        )?;
                    }
                    ArtifactResult::AwaitingApproval(id) => {
                        outcome.blocked = Some(format!(
                            "等待审批 {id}：简报写入需人工批准，批准后重新运行任务继续"
                        ));
                        outcome.blocked_step = Some("artifact".into());
                        return Ok(outcome);
                    }
                    ArtifactResult::Dead(reason) => {
                        units.complete_step(
                            task_id,
                            lease,
                            "artifact",
                            ExecStatus::Failed,
                            &reason,
                            now,
                        )?;
                        // The step failed terminally; fail the task
                        // with the same note instead of leaving it
                        // Running — and surface the failure.
                        let _ = store.fail(task_id, Some(lease), &reason, now);
                        let title = store
                            .get(task_id)
                            .ok()
                            .flatten()
                            .map(|t| t.title)
                            .unwrap_or_else(|| task_id.to_string());
                        notify_task(
                            db,
                            task_id,
                            "failed",
                            Priority::High,
                            &format!("任务《{title}》失败：{reason}"),
                            &format!("task:{task_id}:failed:{reason}"),
                            *tz,
                            now,
                        );
                        // A failed child reports its result (with the
                        // failure kind) and wakes its parent (task 7).
                        let _ = report_child_if_delegated(db, task_id, now);
                        return Err(Error::Invalid(reason));
                    }
                }
            }
            _ => {}
        }
        // A cancel that landed mid-step stops the run before the
        // next step starts (the step that just ran stays recorded).
        if is_cancelled(&store, task_id)? {
            outcome.cancelled = true;
            return Ok(outcome);
        }
        if let KillPoint::AfterStep(name) = opts.kill {
            if name == step.step_id {
                return Err(Error::Invalid(format!(
                    "drill: worker terminated after step {name}"
                )));
            }
        }
    }
    Ok(outcome)
}

/// A triage that ran out of calls returns what it got to. That is not a
/// finished step: the mail it never read would silently be missing from
/// everything after it. The mails already sorted are kept for the next run.
fn triage_finished(r: &hatch_triage::Receipt) -> Result<()> {
    if r.budget_stopped {
        return Err(Error::Model(format!(
            "Budget: 分诊未完成（已处理 {} 封），模型调用次数用完",
            r.processed
        )));
    }
    Ok(())
}

/// Whether the task was cancelled (a control-plane action the worker
/// must respect at the next step boundary).
pub(crate) fn is_cancelled(store: &TaskStore, task_id: &str) -> Result<bool> {
    Ok(store
        .get(task_id)?
        .is_some_and(|t| t.status == TaskStatus::Cancelled))
}

/// Whether the user paused the task (task 5): blocked with kind
/// `paused`. The worker must respect it at the next step boundary,
/// like a cancel — but unlike a cancel it is resumable.
pub(crate) fn is_paused(store: &TaskStore, task_id: &str) -> Result<bool> {
    Ok(store
        .get(task_id)?
        .is_some_and(|t| t.status == TaskStatus::Blocked && t.blocked_kind == BlockedKind::Paused))
}

fn ttl(opts: &WorkerOpts) -> u64 {
    if opts.lease_ttl_secs == 0 {
        DEFAULT_LEASE_TTL_SECS
    } else {
        opts.lease_ttl_secs
    }
}

impl WorkerReport {
    fn with_usage(mut self, calls: u64, prompt: u64, completion: u64) -> Self {
        self.model_calls = calls;
        self.prompt_tokens = prompt;
        self.completion_tokens = completion;
        self
    }
}

fn finished_report(db: &Db, task_id: &str, started: Instant) -> Result<WorkerReport> {
    let units = UnitStore::new(db);
    let steps = units.list_steps(task_id)?;
    let done = steps
        .iter()
        .filter(|s| s.status == ExecStatus::Done)
        .count();
    let total = steps.len();
    let artifact = steps
        .iter()
        .find(|s| s.step_id == "artifact")
        .map(|s| s.output.clone())
        .filter(|o| !o.is_empty())
        .and_then(|o| o.strip_prefix("简报已写入 ").map(PathBuf::from));
    Ok(WorkerReport {
        task_id: task_id.to_string(),
        steps_done: done,
        model_calls: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        artifact,
        duration_ms: started.elapsed().as_millis() as u64,
        steps_total: total,
        blocked: None,
        budget_stopped: false,
        cancelled: false,
        paused: false,
    })
}
