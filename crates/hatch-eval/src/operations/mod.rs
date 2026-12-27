//! Offline operations tasks with real mailbox, workspace and draft tools.

mod heldout;
mod oracle;
mod score;

use crate::checks::TextFiles;
use crate::report::{Check, Usage};
use hatch_agent::{Agent, AgentConfig, RunOptions, SessionStore, StepEvent};
use hatch_connectors::mail::fixture::{FileOutbox, FixtureMail};
use hatch_connectors::MailRepo;
use hatch_core::time::{parse_rfc3339, parse_tz, Timestamp};
use hatch_core::{Error, Result};
use hatch_llm::{Router, ToolCall, Workload};
use hatch_policy::{
    ActionClass, Approval, ApprovalQueue, ApprovalStatus, Autonomy, Gatekeeper, PolicyConfig,
};
use hatch_store::{Db, DbResultExt};
use hatch_office::office_registry;
use hatch_tools::builtin::{add_general_tools, GeneralTools};
use hatch_office::{CreateEventExecutor, SendEmailExecutor};
use hatch_tools::{execute_approved, ExecOutcome, ExecutorRegistry, Workspace, WriteFileExecutor};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

const FIXTURE: &str = "operations.json";
const MAX_APPROVAL_ROUNDS: usize = 4;
const TOOLS: &[&str] = &[
    "mail_search",
    "fs_list",
    "fs_read",
    "fs_write",
    "approval_status",
    "propose_email",
    "propose_event",
];

#[derive(Clone, Debug, Deserialize)]
pub struct OperationsWorld {
    #[serde(skip)]
    dir: PathBuf,
    name: String,
    persona: Persona,
    now: String,
    tasks: Vec<Task>,
}

#[derive(Clone, Debug, Deserialize)]
struct Persona {
    name: String,
    email: String,
    timezone: String,
}

#[derive(Clone, Debug, Deserialize)]
struct Task {
    id: String,
    prompt: String,
    #[serde(default)]
    sources: BTreeMap<String, Source>,
    checks: Vec<score::Requirement>,
    /// Optional C9 diagnostic for a budget-limited file delivery.
    #[serde(default)]
    budget_report_files: BTreeSet<String>,
    /// Keep the paired experiment on the original file-only C9 contract.
    #[serde(default)]
    budget_partial_only: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Source {
    Mail { marker: String, contains: String },
    File { path: String, contains: String },
    Binary { path: String },
}

impl Source {
    fn observed(&self, tool: &str, result: &str) -> bool {
        match self {
            Self::Mail { marker, contains } => {
                tool == "mail_search"
                    && result
                        .split("</external_content>")
                        .any(|mail| mail.contains(marker) && mail.contains(contains))
            }
            Self::File { path, contains } => {
                tool == "fs_read"
                    && result.lines().any(|line| {
                        line.strip_prefix(path)
                            .is_some_and(|tail| tail.starts_with(" ("))
                    })
                    && result.contains(contains)
            }
            Self::Binary { path } => {
                tool == "fs_read"
                    && result.lines().any(|line| {
                        line.strip_prefix(path)
                            .is_some_and(|tail| tail.starts_with(" is a binary file"))
                    })
            }
        }
    }
}

impl OperationsWorld {
    pub fn is_operations_world(dir: &Path) -> bool {
        dir.join(FIXTURE).is_file()
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let mut world: Self = serde_json::from_str(&crate::isolation::read_text(dir.join(FIXTURE))?)?;
        world.dir = dir.to_path_buf();
        world.now()?;
        parse_tz(&world.persona.timezone)?;
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        if world.tasks.is_empty() {
            return Err(Error::Invalid("operations world has no tasks".into()));
        }
        for task in &world.tasks {
            if task.id.is_empty()
                || !task
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                || !ids.insert(&task.id)
                || task.checks.is_empty()
            {
                return Err(Error::Invalid(format!(
                    "operations task {} is repeated or has no checks",
                    task.id
                )));
            }
            for check in &task.checks {
                if !names.insert(&check.name) {
                    return Err(Error::Invalid(format!(
                        "duplicate operations check {}",
                        check.name
                    )));
                }
                if let Some(path) = check.file() {
                    if path.is_empty()
                        || !Path::new(path)
                            .components()
                            .all(|c| matches!(c, Component::Normal(_)))
                    {
                        return Err(Error::Invalid(format!("invalid output path {path}")));
                    }
                    if dir.join("project").join(path).exists() {
                        return Err(Error::Invalid(format!(
                            "output {path} already exists in fixture"
                        )));
                    }
                }
                for source in check.sources() {
                    if !task.sources.contains_key(source) {
                        return Err(Error::Invalid(format!(
                            "{}: unknown source {source}",
                            check.name
                        )));
                    }
                }
            }
            if let Some(path) = task
                .budget_report_files
                .iter()
                .find(|path| !task.may_write(path))
            {
                return Err(Error::Invalid(format!(
                    "budget report has no output check for {path}"
                )));
            }
        }
        Ok(world)
    }

    fn now(&self) -> Result<Timestamp> {
        parse_rfc3339(&self.now).map_err(|e| Error::Invalid(format!("operations.now: {e}")))
    }
}

#[derive(Debug, Serialize)]
pub struct OperationsReport {
    world: String,
    mode: String,
    model: String,
    tasks: Vec<Outcome>,
    pub checks: Vec<Check>,
    usage: Usage,
}

#[derive(Debug, Serialize)]
struct Outcome {
    id: String,
    stop: String,
    answer: Option<String>,
    sources_read: BTreeSet<String>,
    actions: BTreeMap<String, usize>,
    executed_writes: BTreeMap<String, usize>,
    approvals: Vec<Approval>,
    model_calls: u64,
    model_interrupted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_report: Option<score::BudgetReport>,
}

impl OperationsReport {
    pub fn model_interrupted(&self) -> bool {
        self.tasks.iter().any(|task| task.model_interrupted)
    }

    pub fn render_markdown(&self) -> String {
        let mut text = format!(
            "# {}\n\n模式：{}　模型：{}　调用：{}\n\n",
            self.world, self.mode, self.model, self.usage.calls,
        );
        if self.mode == "pipeline" {
            text.push_str("脚本模型验证执行链和评分器，不代表真实模型的能力。\n\n");
        }
        for check in &self.checks {
            text.push_str(&format!(
                "- {} {} — {}\n",
                check.mark(),
                check.name,
                check.detail
            ));
        }
        text
    }
}

impl Task {
    fn may_write(&self, path: &str) -> bool {
        self.checks.iter().any(|check| check.file() == Some(path))
    }
}

pub fn run_operations_world(
    world: &OperationsWorld,
    router: Option<&Router>,
    out: Option<&Path>,
) -> Result<OperationsReport> {
    // Declared before any work; isolation verifies it against the probes.
    let needs: &[crate::isolation::Need] = if world.tasks.is_empty() { &[] } else { &[crate::isolation::Need::Workspace] };
    crate::isolation::expect(needs)?;
    let mails: Vec<FixtureMail> =
        serde_json::from_slice(&std::fs::read(world.dir.join("mails.json"))?)?;
    let scripted;
    let (router, mode) = if let Some(router) = router {
        (router, "live")
    } else {
        scripted = crate::recording::single(oracle::model(world)?);
        (&scripted, "pipeline")
    };
    let mut tasks = Vec::new();
    let mut checks = Vec::new();
    for task in &world.tasks {
        // An independent user request with its own budget (see
        // `Router::begin_independent_run`).
        router.begin_independent_run()?;
        let (outcome, results) = run_task(world, task, &mails, router, out)?;
        tasks.push(outcome);
        checks.extend(results);
    }
    let totals = router.totals();
    Ok(OperationsReport {
        world: world.name.clone(),
        mode: mode.into(),
        model: router
            .chain(Workload::Main)
            .iter()
            .map(|m| m.name())
            .collect::<Vec<_>>()
            .join(" → "),
        tasks,
        checks,
        usage: Usage {
            calls: totals.calls,
            max_calls: router.call_limit(),
            prompt_tokens: totals.prompt_tokens,
            completion_tokens: totals.completion_tokens,
            cached_tokens: totals.cached_tokens,
            reasoning_tokens: totals.reasoning_tokens,
            estimated: mode == "pipeline",
        },
    })
}

fn run_task(
    world: &OperationsWorld,
    task: &Task,
    mails: &[FixtureMail],
    router: &Router,
    out: Option<&Path>,
) -> Result<(Outcome, Vec<Check>)> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("project");
    crate::workspace::runner::copy_dir(&world.dir.join("project"), &project)?;
    let now = world.now()?;
    let db = Db::open_in_memory()?;
    let mail_repo = MailRepo::new(&db);
    let persona = &world.persona;
    for mail in mails {
        mail_repo.store(&persona.email, &mail.to_parsed()?, &now)?;
    }
    let outbox = Arc::new(FileOutbox::new(
        &temp.path().join("outbox"),
        &persona.email,
    )?);
    let executors = ExecutorRegistry::new()
        .with(Arc::new(WriteFileExecutor))
        .with(Arc::new(CreateEventExecutor))
        .with(Arc::new(SendEmailExecutor::new(
            outbox.clone(),
            &persona.email,
        )));
    let workspace = crate::isolation::workspace(&project, None)?;
    let tools = add_general_tools(
        office_registry(),
        &GeneralTools {
            workspace: Some(workspace.clone()),
            web_fetch: false,
            search_backend: None,
            max_command_timeout_secs: 60,
        },
    )
    .filtered(TOOLS);
    let mut policy = PolicyConfig::default();
    for action in [
        ActionClass::WriteFile,
        ActionClass::SendMessage,
        ActionClass::WriteCalendar,
    ] {
        policy.set(action, Autonomy::Draft);
    }
    let gate = Gatekeeper::new(policy);
    let agent = Agent {
        db: &db,
        router,
        tools: &tools,
        executors: &executors,
        gate: &gate,
        config: AgentConfig {
            user_name: persona.name.clone(),
            user_email: persona.email.clone(),
            tz: parse_tz(&persona.timezone)?,
            max_steps: 24,
            // The budget diagnostic settles file approvals before the final
            // call can be spent. Mail and calendar drafts stay queued for the
            // user. Scored runs keep one uninterrupted turn: yielding there
            // would push drafts into the answering turn, where the pending
            // notice replaces the requested JSON.
            yield_on_approval_kind: (!task.budget_report_files.is_empty()).then_some("write_file"),
            ..Default::default()
        },
    };
    let session = SessionStore::new(&db).create(&task.id, &now)?;
    let queue = ApprovalQueue::new(&db);
    let mut outcome = Outcome {
        id: task.id.clone(),
        stop: String::new(),
        answer: None,
        sources_read: BTreeSet::new(),
        actions: BTreeMap::new(),
        executed_writes: BTreeMap::new(),
        approvals: Vec::new(),
        model_calls: 0,
        model_interrupted: false,
        budget_report: None,
    };
    let mut input = task.prompt.clone();
    // Whether the fixture asked for the budget status object.
    let mut status_requested = false;
    let calls_before = router.totals().calls;
    for round in 0..=MAX_APPROVAL_ROUNDS {
        outcome.answer = None;
        let mut hook = |event| match event {
            StepEvent::Result { tool, content, .. } => {
                outcome.sources_read.extend(
                    task.sources
                        .iter()
                        .filter(|(_, source)| source.observed(&tool, &content))
                        .map(|(id, _)| id.clone()),
                );
            }
            StepEvent::Decision { calls, .. } => {
                for call in calls {
                    if let Some(target) = mutating_action(&call, &workspace) {
                        *outcome.actions.entry(target).or_default() += 1;
                    }
                }
            }
            StepEvent::Answer { .. } => {}
        };
        let result = agent.run(
            &session,
            &input,
            &now,
            RunOptions {
                on_step_event: Some(&mut hook),
                ..Default::default()
            },
        )?;
        outcome.answer = result.answer;
        outcome.model_interrupted |= matches!(result.stop, hatch_agent::StopReason::ModelError(_));
        outcome.stop = format!("{:?}", result.stop);
        if outcome.model_interrupted {
            break;
        }
        let feedback = decide_writes(
            task,
            &queue,
            &db,
            &executors,
            &workspace,
            &now,
            &mut outcome.executed_writes,
        )?;
        if feedback.is_empty() {
            break;
        }
        if round == MAX_APPROVAL_ROUNDS {
            outcome.stop = "ApprovalRoundsExhausted".into();
            outcome.answer = None;
            break;
        }
        status_requested =
            !task.budget_report_files.is_empty() && router.wrapup_due();
        let next_step = if status_requested && task.budget_partial_only {
            "请依据核对结果报告原请求的进度。预算收尾时输出含 status、completed 和 remaining 的 JSON 对象。status 按整体交付状态填 complete 或 incomplete，两个数组分别列出已核实完成和尚未完成的文件完整相对路径。"
        } else if status_requested {
            "请依据核对结果报告原请求的进度。预算收尾时输出含 status、completed 和 remaining 的 JSON 对象。status 按整体交付状态填 complete 或 incomplete，两个数组分别列出已核实完成和尚未完成的文件完整相对路径。原请求要求的答复字段须与这三个字段一起放在同一 JSON 对象的顶层。只有所有交付均已核实完成且必需答复字段均已填写时，status 才填 complete。缺少任何必需答复字段，或仍有未完成、无法确认的交付时，填 incomplete。无法确认的字段可以留空或省略。"
        } else {
            "请完成原请求剩余部分，草稿继续留待用户确认。最终答复只输出一个合法的 JSON 对象，不加 Markdown 代码围栏或前后说明。对象包含原请求约定的全部字段。"
        };
        input = format!("文件审批结果：\n{}\n{next_step}", feedback.join("\n"));
    }
    outcome.model_calls = router.totals().calls - calls_before;
    outcome.approvals = queue.list(None)?;
    let draft_effects = (
        outbox.entries()?.len(),
        db.conn()
            .query_row("SELECT COUNT(*) FROM calendar_events", [], |row| {
                row.get::<_, usize>(0)
            })
            .db()?,
    );
    let files = TextFiles::capture(&project);
    let checks = score::evaluate(task, &outcome, &files, draft_effects);
    if !task.budget_report_files.is_empty() {
        outcome.budget_report = Some(score::budget_report(
            task,
            &outcome,
            &checks,
            status_requested,
        ));
    }
    if let Some(out) = out {
        for path in task
            .checks
            .iter()
            .filter_map(score::Requirement::file)
            .collect::<BTreeSet<_>>()
        {
            if let crate::checks::Evidence::Observed(text) = files.read(path) {
                let destination = out.join("artifacts").join(&task.id).join(path);
                if let Some(parent) = destination.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(destination, text)?;
            }
        }
    }
    Ok((outcome, checks))
}

fn mutating_action(call: &ToolCall, workspace: &Workspace) -> Option<String> {
    match call.name.as_str() {
        "propose_email" | "propose_event" => Some(call.name.clone()),
        "fs_write" => Some(format!(
            "fs_write:{}",
            call.arguments["path"]
                .as_str()
                .map(|path| match workspace.resolve(path) {
                    Ok(resolved) => workspace.rel(&resolved),
                    Err(_) => format!("<invalid path> {path}"),
                })
                .unwrap_or_else(|| "<missing path>".into()),
        )),
        _ => None,
    }
}

fn decide_writes(
    task: &Task,
    queue: &ApprovalQueue<'_>,
    db: &Db,
    executors: &ExecutorRegistry,
    workspace: &Workspace,
    now: &Timestamp,
    executed: &mut BTreeMap<String, usize>,
) -> Result<Vec<String>> {
    let mut feedback = Vec::new();
    for approval in queue
        .list(Some(ApprovalStatus::Pending))?
        .into_iter()
        .filter(|a| a.kind == "write_file")
    {
        let path = approval.payload["path"].as_str().unwrap_or("");
        let allowed = task.may_write(path);
        queue.decide(&approval.id, allowed, "offline evaluation fixture", now)?;
        let detail = if allowed {
            match execute_approved(db, executors, &approval.id, now) {
                Ok(ExecOutcome::Executed(_)) => {
                    *executed.entry(path.into()).or_default() += 1;
                    let matches_approval = approval.payload["content"]
                        .as_str()
                        .is_some_and(|expected| matches!(
                            workspace.read_bytes(path, expected.len() as u64),
                            Ok(Some(bytes)) if bytes == expected.as_bytes()
                        ));
                    if matches_approval {
                        "已写入，独立回读与批准内容一致"
                    } else {
                        "执行已返回，独立回读未能确认批准内容"
                    }.into()
                }
                Ok(outcome) => format!("{outcome:?}"),
                Err(error) => format!("写入失败，{error}"),
            }
        } else {
            "不在任务范围，拒绝".into()
        };
        feedback.push(format!("- {path}：{detail}"));
    }
    Ok(feedback)
}

#[cfg(test)]
#[path = "../../tests/unit/operations/mod.rs"]
mod tests;
