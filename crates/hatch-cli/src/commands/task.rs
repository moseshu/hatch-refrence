//! `hatch task` — durable tasks (M0 item 6, M1 extended).
//!
//! - `task create [--kind K] [--max-model-calls N]` — create a task
//!   (queued).
//! - `task show <id>` — task row + plan version + budget + steps
//!   (with approval/receipt ids) + recent events. The plan card
//!   (task 5): goal, steps with expected + current step + done marks,
//!   per-step receipt/evidence, plan version, approvals with status,
//!   blocked reason.
//! - `task list [--status S] [--limit N]` — the ledger projection
//!   (task 5): id, kind, title, status, plan version, step progress,
//!   pending approvals, lease. A task appears exactly once.
//! - `task pause <id> [--note N]` — pause (task 5): the task stops
//!   claiming new steps and stays resumable, unlike cancel.
//! - `task edit-step <id> --step S --expected-version V [--title T]
//!   [--tool T] [--arguments JSON] [--expected E]` — edit a pending
//!   step (task 5) through the §10.2 version mechanism.
//! - `task replan <id> --expected-version V --steps S1,S2 --reason R`
//!   — locally replan (task 6): reset only the named steps under a
//!   new plan version; the rest keep their receipts.
//! - `task delegate --task <id> --step S --title T [--kind K]`
//!   — delegate one parent step to a child task (task 7): the child
//!   is a first-class ledger task with its own budget.
//! - `task consume --task <id>` — consume completed children (task
//!   7): merge their evidence exactly once.
//! - `task events <id> [--after <seq>] [--limit <n>]` — the event log
//!   from a cursor (a reconnecting client resumes here).
//! - `task run --world <dir> --out <dir> [--task <id>] [--kind K]
//!   [--live] [--max-model-calls N]` — run the worker on this host's
//!   database until the task completes, pauses on an approval, or
//!   pauses on its budget. The client may exit while it runs: the
//!   task lives in the database, and `task show` / `task events`
//!   read its progress back.

use super::task_control::{
    cancel_task, pause_task, resume_task_with_budget, resume_task_with_driver,
};
use super::task_driver::Driver;
use super::task_delegate::{consume_task, delegate_task};
use super::task_edit::edit_step;
use super::task_kinds::{is_known_kind, DEFAULT_KIND, KNOWN_KINDS};
use super::task_replan::replan_task;
use super::task_view::{detail, list_summaries, render_detail, render_summary_line};
use super::task_run_params::RunParams;
use super::task_worker::{run_worker, WorkerOpts};
use crate::app::App;
use crate::config::home_dir;
use anyhow::{anyhow, Context, Result};
use clap::Subcommand;
use hatch_core::time::now as now_ts;
use hatch_tasks::{CreateOutcome, EventLog, StepEdit, TaskStatus, TaskStore};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The `Task` variant holds `TaskCmd`, whose `Run` variant carries
/// many CLI flags — the size
/// spread is expected, not a design smell.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
pub enum TaskCmd {
    /// Create a task (queued, not yet claimed).
    Create {
        /// Human-readable title.
        #[arg(long)]
        title: String,
        /// Task kind (default `react`: work on what is asked, no account needed).
        #[arg(long)]
        kind: Option<String>,
        /// What to do, when the title alone does not say it.
        #[arg(long)]
        prompt: Option<String>,
        /// Model-call budget (0 = unlimited, default 0).
        #[arg(long, default_value_t = 0)]
        max_model_calls: u64,
    },
    /// Show a task: status, lease, steps, recent events.
    Show {
        /// Task id (`tsk_…`).
        id: String,
    },
    /// List tasks (task 5): the ledger projection — id, kind, title,
    /// status, plan version, step progress, pending approvals, lease.
    /// A task appears exactly once; a duplicate row is a bug.
    List {
        /// Only tasks in this status (queued/running/waiting/blocked/
        /// done/failed/cancelled).
        #[arg(long)]
        status: Option<String>,
        /// Maximum tasks to return (default 50).
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// List events for a task from a sequence cursor.
    Events {
        /// Task id (`tsk_…`).
        id: String,
        /// Only events with `seq` greater than this (default 0).
        #[arg(long, default_value_t = 0)]
        after: i64,
        /// Maximum events to return (default 50).
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Apply a versioned mid-task command (§10.2): the command
    /// carries the plan version the user saw; a stale version is
    /// rejected as expired, and a successful one bumps the version
    /// and invalidates older approvals. P1: the command may carry a
    /// structured step edit (`--edit`), or a `把X改成Y` replacement
    /// in the summary — either is resolved to a validated step edit
    /// among unexecuted steps only; an ambiguous target blocks.
    Command {
        /// Task id (`tsk_…`).
        id: String,
        /// The plan version the user saw when issuing the command.
        #[arg(long)]
        expected_version: u64,
        /// What changed (recorded, and — when it carries a step
        /// edit — applied to the steps).
        #[arg(long)]
        summary: String,
        /// A structured step edit as a JSON object
        /// (`{"step": <id|title|keyword>, "title"?|…}`).
        #[arg(long)]
        edit: Option<String>,
    },
    /// Cancel a task (the worker stops at the next step boundary;
    /// the task's pending approvals are invalidated).
    Cancel {
        /// Task id (`tsk_…`).
        id: String,
        /// Why it was cancelled.
        #[arg(long, default_value = "")]
        note: String,
    },
    /// Pause a task (task 5): it stops claiming new steps at the
    /// next step boundary and stays readable as blocked/paused;
    /// resume with `task run --task`. Unlike cancel, not terminal.
    Pause {
        /// Task id (`tsk_…`).
        id: String,
        /// Why it was paused.
        #[arg(long, default_value = "")]
        note: String,
    },
    /// Resume a task that is paused, waits for a model, stopped for a
    /// human who has now dealt with it, or waits for the user to
    /// confirm how to run it (`--driver`); the resident
    /// worker continues it from the breakpoint.
    Resume {
        /// Task id (`tsk_…`).
        id: String,
        /// Execution driver to record: `live` (the configured models)
        /// or `scripted` (offline, fixture worlds only). Required for
        /// a task blocked on `confirm`.
        #[arg(long)]
        driver: Option<String>,
        /// A larger model-call budget in total, for a task that spent
        /// the one it had.
        #[arg(long, conflicts_with = "driver")]
        max_model_calls: Option<u64>,
        /// Why it was resumed.
        #[arg(long, default_value = "")]
        note: String,
    },
    /// Edit a pending step (task 5): change a step that has not run
    /// yet (title/tool/arguments/expected). The command carries the
    /// plan version the user saw; a stale version is rejected, a
    /// successful edit bumps the version and invalidates old
    /// approvals. Editing a running/done/failed step is refused.
    EditStep {
        /// Task id (`tsk_…`).
        id: String,
        /// Step id.
        #[arg(long)]
        step: String,
        /// The plan version the user saw when issuing the command.
        #[arg(long)]
        expected_version: u64,
        /// New title (omit = leave unchanged).
        #[arg(long)]
        title: Option<String>,
        /// New tool (omit = leave unchanged).
        #[arg(long)]
        tool: Option<String>,
        /// New arguments as a JSON object (omit = leave unchanged).
        #[arg(long)]
        arguments: Option<String>,
        /// New acceptance (omit = leave unchanged).
        #[arg(long)]
        expected: Option<String>,
    },
    /// Locally replan a task (task 6): when a resource version
    /// changed, reset only the named steps so they run again under a
    /// new plan version; the other steps keep their status, output
    /// and receipts. The command carries the plan version the user
    /// saw; a stale version is rejected. The new version invalidates
    /// old approvals and needs a fresh approval round.
    Replan {
        /// Task id (`tsk_…`).
        id: String,
        /// The plan version the user saw when issuing the command.
        #[arg(long)]
        expected_version: u64,
        /// Steps to redo, comma-separated step ids.
        #[arg(long, value_delimiter = ',')]
        steps: Vec<String>,
        /// Why the resource version changed.
        #[arg(long)]
        reason: String,
    },
    /// Delegate one parent step to a child task (task 7): the child
    /// is a first-class ledger task with its own budget.
    Delegate {
        /// Parent task id (`tsk_…`).
        #[arg(long)]
        task: String,
        /// Step id the child does.
        #[arg(long)]
        step: String,
        /// Child task kind (default `react`).
        #[arg(long)]
        kind: Option<String>,
        /// Child task title.
        #[arg(long)]
        title: String,
        /// Child model-call budget (0 = unlimited, default 0).
        #[arg(long, default_value_t = 0)]
        budget: u64,
    },
    /// Consume completed children of a parent task (task 7).
    Consume {
        /// Parent task id (`tsk_…`).
        #[arg(long)]
        task: String,
    },
    /// Run the worker for a task (or a fresh task of `--kind`).
    Run {
        /// Eval world directory (e.g. `eval/worlds/meeting-brief`).
        /// Omit it for a task that works on the user's own request.
        #[arg(long)]
        world: Option<PathBuf>,
        /// Output directory for the brief artifact.
        #[arg(long)]
        out: PathBuf,
        /// Resume this task instead of creating a new one.
        #[arg(long)]
        task: Option<String>,
        /// Task kind for a fresh task (default `react`; name one with
        /// `--world`).
        #[arg(long)]
        kind: Option<String>,
        /// Run the steps on the real model (same env vars as
        /// `hatch eval --live`); default is the scripted model.
        #[arg(long)]
        live: bool,
        /// Model-call budget for this run (0 = the task's stored
        /// budget, 0 on a fresh task = unlimited).
        #[arg(long, default_value_t = 0)]
        max_model_calls: u64,
        /// Run the worker detached: return immediately, write the
        /// worker's output to a log file in the output dir, and read
        /// progress with `task show` / `task events`.
        #[arg(long)]
        background: bool,
        /// Lease TTL in seconds (default 300).
        #[arg(long, default_value_t = 300)]
        lease_ttl_secs: u64,
        /// `fixture`; an earlier version also took `gmail`.
        #[arg(long, default_value = "fixture", hide = true)]
        source: String,
        /// Task title (default derives from the kind or the prompt).
        #[arg(long)]
        title: Option<String>,
        /// Instruction for carrying out the task's goal (not with
        /// `--world`); it is given to the model with the goal, never instead of it.
        #[arg(long)]
        prompt: Option<String>,
    },
    /// The private notification inbox (task 8): task events — approval
    /// requested, completed, failed — that the worker sent to the user.
    /// Undelivered first; `--all` includes delivered ones.
    Inbox {
        /// Only notifications about this task (`tsk_…`).
        #[arg(long)]
        task: Option<String>,
        /// Include delivered notifications.
        #[arg(long)]
        all: bool,
        /// Mark the listed notifications delivered.
        #[arg(long)]
        mark_delivered: bool,
    },
}

pub fn run(home: Option<&Path>, cmd: TaskCmd) -> Result<()> {
    let app = App::open(home)?;
    let store = TaskStore::new(&app.db);
    let now = now_ts();
    match cmd {
        TaskCmd::Create {
            title,
            kind,
            prompt,
            max_model_calls,
        } => {
            // Task 9: the new-task entry flag closes creation, never
            // reads. Resume / show / events / receipts do not call
            // this gate.
            hatch_release::ensure_new_task_entry(&app.db)?;
            let kind = kind.unwrap_or_else(|| DEFAULT_KIND.into());
            if !is_known_kind(&kind) {
                return Err(anyhow!(
                    "未知任务 kind {kind}（已知 kind：{}）",
                    KNOWN_KINDS.join("、")
                ));
            }
            let task = if kind == DEFAULT_KIND {
                create_open_task(&app.db, Some(title), prompt, None, max_model_calls, &now)?
            } else {
                if prompt.is_some() {
                    return Err(anyhow!("--prompt 只用于 kind {DEFAULT_KIND}"));
                }
                let task = store.create(&kind, &title, "cli", "", 3, None, &now)?;
                if max_model_calls > 0 {
                    store.set_budget(&task.id, max_model_calls, &now)?;
                }
                task
            };
            println!("task {}  queued", task.id);
            println!("kind: {}", task.kind);
            println!("title: {}", task.title);
            if max_model_calls > 0 {
                println!("budget: {max_model_calls} 次模型调用");
            }
            Ok(())
        }
        TaskCmd::Show { id } => {
            let d = detail(&app.db, &id)?;
            print!("{}", render_detail(&d));
            let log = EventLog::new(&app.db);
            for ev in log.events_since(&id, 0, 20)? {
                println!("  #{} {:<16} {} {}", ev.seq, ev.kind, ev.step_id, ev.detail);
            }
            Ok(())
        }
        TaskCmd::List { status, limit } => {
            let status = match status {
                Some(s) => Some(match s.as_str() {
                    "queued" => TaskStatus::Queued,
                    "running" => TaskStatus::Running,
                    "waiting" => TaskStatus::Waiting,
                    "blocked" => TaskStatus::Blocked,
                    "done" => TaskStatus::Done,
                    "failed" => TaskStatus::Failed,
                    "cancelled" => TaskStatus::Cancelled,
                    _ => {
                        return Err(anyhow!(
                        "未知任务状态 {s}（queued/running/waiting/blocked/done/failed/cancelled）"
                    ))
                    }
                }),
                None => None,
            };
            let summaries = list_summaries(&app.db, status, limit)?;
            for s in &summaries {
                println!("{}", render_summary_line(s));
            }
            println!("{} 个任务", summaries.len());
            Ok(())
        }
        TaskCmd::Events { id, after, limit } => {
            let log = EventLog::new(&app.db);
            for ev in log.events_since(&id, after, limit)? {
                println!("{} {:<16} {} {}", ev.seq, ev.kind, ev.step_id, ev.detail);
            }
            Ok(())
        }
        TaskCmd::Inbox {
            task,
            all,
            mark_delivered,
        } => {
            let n = hatch_policy::Notifier::new(&app.db, hatch_policy::AttentionPolicy::default());
            let list = n.list(task.as_deref())?;
            let shown: Vec<_> = list
                .into_iter()
                .filter(|m| all || !m.delivered)
                .collect();
            if shown.is_empty() {
                println!("收件箱是空的。");
                return Ok(());
            }
            for m in &shown {
                let task_part = if m.task_id.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", m.task_id)
                };
                let kind_part = if m.kind.is_empty() {
                    String::new()
                } else {
                    format!(" {}", m.kind)
                };
                let read_part = if m.delivered { " [已读]" } else { "" };
                println!(
                    "{} {}{}{} [{}]{} {}",
                    m.ts, m.delivery, kind_part, task_part, m.priority, read_part, m.text
                );
            }
            if mark_delivered {
                let ids: Vec<String> = shown.iter().map(|m| m.id.clone()).collect();
                let done = n.mark_delivered(&ids)?;
                println!("已标记 {done} 条为已读。");
            }
            Ok(())
        }
        TaskCmd::Command {
            id,
            expected_version,
            summary,
            edit,
        } => {
            let parsed = match &edit {
                Some(json) => Some(super::task_command_edit::CommandEdit::from_json(
                    &serde_json::from_str(json)
                        .map_err(|e| anyhow::anyhow!("--edit 不是合法 JSON：{e}"))?,
                )?),
                None => None,
            };
            let msg = super::task_command_edit::apply_command_edit(
                &app.db,
                &id,
                expected_version,
                &summary,
                parsed.as_ref(),
                "cli",
                &now,
            )?;
            println!("{msg}");
            Ok(())
        }
        TaskCmd::Cancel { id, note } => {
            let msg = cancel_task(&app.db, &id, &note, &now)?;
            println!("{msg}");
            Ok(())
        }
        TaskCmd::Pause { id, note } => {
            let msg = pause_task(&app.db, &id, &note, &now)?;
            println!("{msg}");
            Ok(())
        }
        TaskCmd::Resume {
            id,
            driver,
            max_model_calls,
            note,
        } => {
            let driver = driver.as_deref().map(Driver::parse).transpose()?;
            let msg = match max_model_calls {
                Some(max) => resume_task_with_budget(&app.db, &id, &note, max, &now)?,
                None => resume_task_with_driver(&app.db, &id, &note, driver, &now)?,
            };
            println!("{msg}");
            Ok(())
        }
        TaskCmd::EditStep {
            id,
            step,
            expected_version,
            title,
            tool,
            arguments,
            expected,
        } => {
            let arguments = match arguments {
                Some(a) => {
                    let v: serde_json::Value =
                        serde_json::from_str(&a).context("arguments 必须是 JSON 对象")?;
                    if !v.is_object() {
                        return Err(anyhow!("arguments 必须是 JSON 对象"));
                    }
                    Some(v)
                }
                None => None,
            };
            if title.is_none() && tool.is_none() && arguments.is_none() && expected.is_none() {
                return Err(anyhow!(
                    "没有要改的内容（至少给一个 --title/--tool/--arguments/--expected）"
                ));
            }
            let edit = StepEdit {
                title,
                tool,
                arguments,
                expected,
            };
            let msg = edit_step(&app.db, &id, &step, expected_version, &edit, "cli", &now)?;
            println!("{msg}");
            Ok(())
        }
        TaskCmd::Replan {
            id,
            expected_version,
            steps,
            reason,
        } => {
            let msg = replan_task(&app.db, &id, expected_version, &steps, &reason, "cli", &now)?;
            println!("{msg}");
            Ok(())
        }
        TaskCmd::Delegate {
            task,
            step,
            kind,
            title,
            budget,
        } => {
            let kind = kind.unwrap_or_else(|| DEFAULT_KIND.into());
            if !is_known_kind(&kind) {
                return Err(anyhow!(
                    "未知任务 kind {kind}（已知 kind：{}）",
                    KNOWN_KINDS.join("、")
                ));
            }
            let msg = delegate_task(&app.db, &task, &step, &kind, &title, budget, &now)?;
            println!("{msg}");
            Ok(())
        }
        TaskCmd::Consume { task } => {
            let msg = consume_task(&app.db, &task, &now)?;
            println!("{msg}");
            Ok(())
        }
        TaskCmd::Run {
            world,
            out,
            task,
            kind,
            live,
            max_model_calls,
            background,
            lease_ttl_secs,
            source,
            title,
            prompt,
        } => {
            if source != "fixture" {
                return Err(anyhow!(super::task_source::no_such_source(&source)));
            }
            // The user's own request, or a stored task run again from what
            // it recorded.
            let Some(world) = world else {
                let run = StoredRun {
                    out,
                    task,
                    kind,
                    title,
                    prompt,
                    live,
                    max_model_calls,
                    lease_ttl_secs,
                };
                return run_stored(home, app, run, background, &now);
            };
            if task.is_none() && kind.is_none() {
                return Err(anyhow!(
                    "在夹具世界上新建任务要用 --kind 指明类型（{}）",
                    super::task_kinds::OFFICE_FLOWS.join("、")
                ));
            }
            // M1: `--background` spawns a detached child running the
            // same command in the foreground and returns immediately;
            // the child's stdout/stderr go to a log file in the output
            // dir, and progress is read with `task show` / `task events`.
            if background {
                let msg = spawn_background(
                    home,
                    Some(&world),
                    &out,
                    task,
                    kind,
                    live,
                    max_model_calls,
                    lease_ttl_secs,
                )?;
                println!("{msg}");
                return Ok(());
            }
            // M1: `--live` runs the steps on the real model (the same
            // env vars as `hatch eval --live`); the default stays the
            // scripted model, so CI makes zero real calls.
            let router = if live {
                Some(Arc::new(app.router(app.default_limits())?))
            } else {
                None
            };
            // P0 (approval unification): the worker settles
            // decided-but-unexecuted approvals on resume, through
            // the shared service — it needs this run's app.
            let app = Arc::new(app);
            let opts = WorkerOpts {
                task_id: task,
                kind,
                lease_ttl_secs,
                now_override: None,
                kill: Default::default(),
                router,
                router_error: None,
                app: Some(Arc::clone(&app)),
                max_model_calls: if max_model_calls > 0 {
                    Some(max_model_calls)
                } else {
                    None
                },
            };
            let report = run_worker(&app.db, &world, &out, opts)?;
            print_report(&report, "hatch task run --world <dir> --out <dir>");
            Ok(())
        }
    }
}

/// Create a task that works on what the user asked, with parameters the
/// resident worker can run it from.
fn create_open_task(
    db: &hatch_store::Db,
    title: Option<String>,
    prompt: Option<String>,
    out_dir: Option<&Path>,
    max_model_calls: u64,
    now: &hatch_core::time::Timestamp,
) -> Result<hatch_tasks::Task> {
    let mut body = serde_json::json!({"max_model_calls": max_model_calls});
    if let Some(t) = title {
        body["title"] = t.into();
    }
    if let Some(p) = prompt {
        body["prompt"] = p.into();
    }
    if let Some(d) = out_dir {
        body["out_dir"] = d.to_string_lossy().into();
    }
    let params = RunParams::from_create_body(&body)?;
    let store = TaskStore::new(db);
    let created = db.transaction(|_| {
        let created = store.create_with_params(
            &params.kind,
            &params.title,
            "cli",
            "",
            3,
            None,
            &params.payload_hash()?,
            &params.to_canonical_json()?,
            now,
        )?;
        let CreateOutcome::Created(task) = created else {
            return Err(hatch_core::Error::Invalid("任务没有创建".into()));
        };
        if max_model_calls > 0 {
            store.set_budget(&task.id, max_model_calls, now)?;
        }
        Ok(task)
    })?;
    Ok(created)
}

/// `task run` without a fixture world.
struct StoredRun {
    out: PathBuf,
    task: Option<String>,
    kind: Option<String>,
    title: Option<String>,
    prompt: Option<String>,
    live: bool,
    max_model_calls: u64,
    lease_ttl_secs: u64,
}

fn run_stored(
    home: Option<&Path>,
    app: App,
    run: StoredRun,
    background: bool,
    now: &hatch_core::time::Timestamp,
) -> Result<()> {
    let id = match run.task {
        Some(id) => {
            if run.title.is_some() || run.prompt.is_some() || run.kind.is_some() {
                return Err(anyhow!("继续已有任务时不能改 --kind、--title 或 --prompt"));
            }
            id
        }
        None => {
            if run.kind.as_deref().is_some_and(|k| k != DEFAULT_KIND) {
                return Err(anyhow!("这种任务只能用 --world <dir> 在夹具世界上运行"));
            }
            hatch_release::ensure_new_task_entry(&app.db)?;
            create_open_task(&app.db, run.title, run.prompt, Some(&run.out), run.max_model_calls, now)?.id
        }
    };
    let task = TaskStore::new(&app.db).get(&id)?.ok_or_else(|| anyhow!("task {id} 不存在"))?;
    let Some(mut params) = RunParams::load(&app.db, &id)? else {
        return Err(anyhow!("task {id} 没有记录执行参数，无法继续：请取消后重新提交"));
    };
    if background {
        let msg = spawn_background(
            home, None, &run.out, Some(id), None, run.live, run.max_model_calls, run.lease_ttl_secs,
        )?;
        println!("{msg}");
        return Ok(());
    }
    params.out_dir = Some(run.out);
    params.lease_ttl_secs = run.lease_ttl_secs;
    if run.max_model_calls > 0 {
        params.max_model_calls = run.max_model_calls;
    }
    let router = if run.live {
        Some(Arc::new(app.router(app.default_limits())?))
    } else {
        None
    };
    let app = Arc::new(app);
    let report = super::task_resident::run_with_router(&app, &task, &params, router.clone(), None);
    if let Some(r) = &router {
        app.record_usage(r, &now_ts())?;
    }
    print_report(&report?, "hatch task run --out <dir> --live");
    Ok(())
}

fn print_report(report: &super::task_worker::WorkerReport, rerun_base: &str) {
    if report.cancelled {
        println!("task {} 已取消", report.task_id);
    } else if report.paused {
        println!(
            "task {} 已暂停：{} / {} 步（用户暂停）",
            report.task_id, report.steps_done, report.steps_total
        );
        println!("继续运行：{rerun_base} --task {}", report.task_id);
    } else if let Some(reason) = &report.blocked {
        println!(
            "task {} 已暂停：{} / {} 步",
            report.task_id, report.steps_done, report.steps_total
        );
        println!("{reason}");
        println!("处理后重新运行：{rerun_base} --task {}", report.task_id);
    } else if report.budget_stopped {
        println!(
            "task {} 已暂停：超出模型调用预算（已完成 {} / {} 步，已完成部分见 task show）",
            report.task_id, report.steps_done, report.steps_total
        );
        println!(
            "用更大的预算继续：{rerun_base} --task {} --max-model-calls <N>",
            report.task_id
        );
    } else {
        println!(
            "task {} 完成：{} / {} 步",
            report.task_id, report.steps_done, report.steps_total
        );
    }
    println!(
        "模型调用 {} 次，{} prompt / {} completion tokens，耗时 {} ms",
        report.model_calls,
        report.prompt_tokens,
        report.completion_tokens,
        report.duration_ms
    );
    if report.simulated_calls > 0 {
        println!("离线模拟调用 {} 次（不调用模型，不计入预算）", report.simulated_calls);
    }
    if let Some(a) = &report.artifact {
        println!("结果文件：{}", a.display());
    }
}

/// Spawn a detached copy of this binary running `task run` in the
/// foreground, with its output in a log file under the output dir
/// (M1: minimal background mode, not a daemon). The child shares the
/// same home (and therefore the same database); detaching only drops
/// the handle, it does not kill the child.
#[allow(clippy::too_many_arguments)]
fn spawn_background(
    home: Option<&Path>,
    world: Option<&Path>,
    out: &Path,
    task: Option<String>,
    kind: Option<String>,
    live: bool,
    max_model_calls: u64,
    lease_ttl_secs: u64,
) -> Result<String> {
    let exe = std::env::current_exe().context("找不到当前可执行文件")?;
    let home_path = home_dir(home);
    std::fs::create_dir_all(out).context("创建输出目录失败")?;
    let log_name = match &task {
        Some(id) => format!("worker-{id}.log"),
        None => "worker.log".to_string(),
    };
    let log_path = out.join(log_name);
    let log = std::fs::File::create(&log_path).context("创建后台日志失败")?;
    let log_err = log.try_clone().context("复制日志句柄失败")?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--home").arg(&home_path).arg("task").arg("run");
    if let Some(w) = world {
        cmd.arg("--world").arg(w);
    }
    cmd.arg("--out")
        .arg(out)
        .arg("--lease-ttl-secs")
        .arg(lease_ttl_secs.to_string());
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(log_err));
    if let Some(id) = &task {
        cmd.arg("--task").arg(id);
    }
    if let Some(k) = &kind {
        cmd.arg("--kind").arg(k);
    }
    if live {
        cmd.arg("--live");
    }
    if max_model_calls > 0 {
        cmd.arg("--max-model-calls")
            .arg(max_model_calls.to_string());
    }
    let child = cmd.spawn().context("启动后台 worker 失败")?;
    let pid = child.id();
    // Detach: the child keeps running after the handle is dropped
    // (`kill_on_drop` is not set), and its output stays in the log.
    drop(child);
    let target = match &task {
        Some(id) => format!("task {id}"),
        None => "新任务（id 见日志第一行）".to_string(),
    };
    Ok(format!(
        "后台 worker 已启动（pid {pid}）：{target}；日志：{}；进度：hatch task show <id> / hatch task events <id>",
        log_path.display()
    ))
}
