//! P1 acceptance drill: natural language submitted in chat becomes a
//! durable task the resident worker runs — no CLI run, no manual API
//! call. Script model over a fixture world; no real model, no real
//! accounts.
//!
//! "给我准备明天和李婷的会，看看最近邮件里的决定" → meeting-brief task →
//! resident runs → brief file with sources (the artifact write executes
//! at once under ActNotify, no approval pause).
//!
//! The helpers here are shared by the other task drills.

use crate::app::App;
use crate::commands::approval_service::ApprovalService;
use crate::commands::chat::setup_turn;
use crate::commands::task_resident::ResidentWorker;
use hatch_agent::{Agent, AgentConfig, RunOptions, SessionStore, TurnReport};
use hatch_core::time::now;
use hatch_core::CancelToken;
use hatch_eval::World;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, Router, ToolCall};
use hatch_policy::ApprovalStatus;
use hatch_store::Db;
use hatch_tasks::{TaskApprovals, TaskStatus, TaskStore, UnitStore};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn world_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/meeting-brief")
}

/// A fresh home with a long resident sweep interval, so the worker
/// only runs when the drill sweeps it.
pub(crate) fn setup() -> (Arc<App>, TempDir) {
    let home = TempDir::new().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        "[tasks]\nresident_sweep_secs = 3600\n[user]\nemail = \"alex@corp.example\"\n",
    )
    .unwrap();
    let app = Arc::new(App::open(Some(home.path())).unwrap());
    (app, home)
}

/// Run one chat turn whose scripted model submits `args` through the
/// `submit_goal` tool on its first model call, then answers in text.
/// Returns the turn report.
pub(crate) fn run_chat_submit(app: &Arc<App>, user_text: &str, args: Value) -> TurnReport {
    let setup = setup_turn(app, None).unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    let model = FnModel::new("chat-script", move |_req| {
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(ChatResponse::calls(vec![ToolCall {
                id: "c-submit".into(),
                name: "submit_goal".into(),
                arguments: args.clone(),
            }]))
        } else {
            Ok(ChatResponse::text("已提交，任务在后台跑。"))
        }
    });
    let router = Router::single(Arc::new(model));
    let agent = Agent {
        db: &app.db,
        router: &router,
        tools: &setup.tools,
        executors: &setup.executors,
        gate: &setup.gate,
        config: AgentConfig {
            user_name: app.config.user.name.clone(),
            user_email: app.user_email(),
            tz: app.tz,
            delegation: setup.delegation,
            skills: setup.skill_bodies,
            skill_tools: setup.skill_tools,
            ..Default::default()
        },
    };
    let session = SessionStore::new(&app.db)
        .create("p1-drill", &now())
        .unwrap();
    agent
        .run(
            &session,
            user_text,
            &now(),
            RunOptions {
                on_delta: None,
                cancel: CancelToken::new(),
                observer: None,
                on_step_event: None,
                images: Vec::new(),
            },
        )
        .unwrap()
}

pub(crate) fn status(db: &Db, id: &str) -> TaskStatus {
    TaskStore::new(db).get(id).unwrap().unwrap().status
}

pub(crate) fn only_task(app: &Arc<App>) -> String {
    let tasks = TaskStore::new(&app.db).list(None, 10).unwrap();
    assert_eq!(tasks.len(), 1, "提交后应恰好有一个任务");
    tasks[0].id.clone()
}

/// Sweep until the task reaches `want` (or the deadline).
pub(crate) fn sweep_until(app: &Arc<App>, worker: &mut ResidentWorker, id: &str, want: TaskStatus, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if status(&app.db, id) == want {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        let _ = worker.sweep_once();
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// What the task actually looks like right now — status, error,
/// blocked kind, and every step's status/output — so a sweep
/// timeout fails with something actionable instead of a bare
/// "should be Blocked". Only evaluated when an assertion fails
/// (assert message args are lazy).
pub(crate) fn sweep_detail(app: &Arc<App>, task_id: &str) -> String {
    let task = match TaskStore::new(&app.db).get(task_id) {
        Ok(Some(t)) => t,
        Ok(None) => return format!("任务 {task_id} 不存在"),
        Err(e) => return format!("读任务 {task_id} 失败：{e:#}"),
    };
    let mut s = format!(
        "任务 {}：状态 {:?}，错误：{}，阻塞原因：{:?}",
        task.id, task.status, task.error, task.blocked_kind
    );
    match UnitStore::new(&app.db).list_steps(task_id) {
        Ok(steps) => {
            for st in steps {
                s.push_str(&format!(
                    "\n  步骤 {}（{}）：{:?}，失败分类：{}，输出：{}",
                    st.step_id, st.title, st.status, st.failure_kind, st.output
                ));
            }
        }
        Err(e) => s.push_str(&format!("\n读步骤失败：{e:#}")),
    }
    s
}

/// Approve every pending approval linked to the task, through the
/// shared service (plan / create-event / send / write all go
/// through it, so the right executor runs for each).
pub(crate) fn approve_pending(app: &Arc<App>, task_id: &str) {
    let svc = ApprovalService::new(app);
    let links = TaskApprovals::new(&app.db).for_task(task_id).unwrap();
    for link in links {
        let current = hatch_policy::ApprovalQueue::new(&app.db)
            .get(&link.approval_id)
            .unwrap()
            .status;
        if current == ApprovalStatus::Pending {
            let _ = svc.approve_and_execute(&link.approval_id, "drill approve", false, &now());
        }
    }
}

/// Drive the task to Done: sweep, approve whatever blocks it,
/// repeat. Returns whether it got there.
pub(crate) fn drive_to_done(app: &Arc<App>, worker: &mut ResidentWorker, task_id: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if status(&app.db, task_id) == TaskStatus::Done {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        let _ = worker.sweep_once();
        if status(&app.db, task_id) == TaskStatus::Blocked {
            approve_pending(app, task_id);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn chat_submit_meeting_brief_runs_to_done() {
    let (app, _home) = setup();
    World::load(&world_dir()).unwrap();
    let report = run_chat_submit(
        &app,
        "给我准备明天和李婷的会，看看最近邮件里的决定",
        json!({
            "goal": "给我准备明天和李婷的会，看看最近邮件里的决定",
            "kind": "meeting-brief",
            "world": world_dir().to_string_lossy(),
            "driver": "scripted",
            "source": "fixture",
            "acceptance": ["简报引用每条决定的来源邮件"],
        }),
    );
    assert_eq!(report.stop, hatch_agent::StopReason::Answered);
    let task_id = only_task(&app);
    let task = TaskStore::new(&app.db).get(&task_id).unwrap().unwrap();
    assert_eq!(task.kind, "meeting-brief");
    // The resident worker runs it with no CLI run and no API call:
    // triage + gather + artifact finish in one run — the write
    // executes at once under ActNotify, so nothing blocks.
    let mut worker = ResidentWorker::new(&app);
    assert!(
        sweep_until(&app, &mut worker, &task_id, TaskStatus::Done, 30_000),
        "任务应完成；{}",
        sweep_detail(&app, &task_id)
    );
    // The brief exists and cites its sources.
    let out_dir = app.home.join("task-out").join(&task_id);
    let brief = std::fs::read_to_string(out_dir.join("brief-v1.md")).unwrap();
    assert!(brief.contains("李婷"), "简报应提到李婷：\n{brief}");
    assert!(brief.contains("m201"), "简报应引用来源邮件：\n{brief}");
    assert!(brief.contains("m202"), "简报应引用来源邮件：\n{brief}");
}

static ENV_OVERRIDE_LOCK: Mutex<()> = Mutex::new(());

/// Serialize test overrides of process-wide settings and restore them on drop.
/// Acquire only one guard per test scope, passing every override in that call.
pub(crate) struct EnvGuard {
    old: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

impl EnvGuard {
    pub(crate) fn set(pairs: &[(&'static str, &std::path::Path)]) -> EnvGuard {
        let lock = ENV_OVERRIDE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut old = Vec::new();
        for (key, value) in pairs {
            old.push((*key, std::env::var_os(key)));
            std::env::set_var(key, value);
        }
        EnvGuard { old, _lock: lock }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.old {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}
