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
use hatch_tools::builtin::{add_general_tools, default_registry, GeneralTools};
use hatch_tools::{
    execute_approved, CreateEventExecutor, ExecOutcome, ExecutorRegistry, SendEmailExecutor,
    Workspace, WriteFileExecutor,
};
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
        default_registry(),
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
mod tests {
    use super::*;
    use hatch_llm::scripted::FnModel;
    use hatch_llm::{ChatModel, ChatRequest, ChatResponse};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn bundled(name: &str) -> OperationsWorld {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../eval/worlds")
            .join(name);
        OperationsWorld::load(&dir).unwrap()
    }

    fn altered(
        world: &OperationsWorld,
        mutate: impl Fn(&ChatRequest, &mut ChatResponse) + Send + Sync + 'static,
    ) -> OperationsReport {
        let model = oracle::model(world).unwrap();
        let router = Router::single(Arc::new(FnModel::new(
            "operations-counterexample",
            move |request| {
                let mut response = model.chat(request)?;
                mutate(request, &mut response);
                Ok(response)
            },
        )));
        run_operations_world(world, Some(&router), None).unwrap()
    }

    fn failed(report: &OperationsReport) -> Vec<&str> {
        report
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.name.as_str())
            .collect()
    }

    #[test]
    fn budget_exhaustion_reports_partial_multistep_delivery() {
        check_partial_delivery(false);
    }

    #[test]
    fn output_budget_reports_partial_delivery_as_process_failure() {
        check_partial_delivery(true);
    }

    fn check_partial_delivery(output_limited: bool) {
        let mut world = bundled("multistep-completion");
        world.tasks[0].budget_report_files = ["out/handoff.md", "out/roster.csv", "out/equipment.json"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let tape = oracle::model(&world).unwrap();
        let router = Router::single(Arc::new(FnModel::new("budget-replay", move |request| {
            if request.tools.is_empty() {
                let context = request.messages.iter().map(|m| m.text_content()).collect::<Vec<_>>().join("\n");
                assert!(context.contains("out/handoff.md：已写入，独立回读与批准内容一致"));
                assert!(context.contains("This is the last available model call"));
                assert!(context.contains("原请求要求的答复字段须与这三个字段一起放在同一 JSON 对象的顶层"));
                assert!(context.contains("缺少任何必需答复字段，或仍有未完成、无法确认的交付时，填 incomplete"));
                return Ok(ChatResponse::text(json!({
                    "status": "incomplete",
                    "completed": ["out/handoff.md"],
                    "remaining": ["out/roster.csv", "out/equipment.json"]
                }).to_string()));
            }
            let mut response = tape.chat(request)?;
            if response.tool_calls.iter().any(|call| call.name == "fs_write") {
                response.tool_calls.truncate(1);
            }
            response.usage.completion_tokens = 400;
            Ok(response)
        })));
        let router = if output_limited {
            router.with_max_calls(10).with_max_output_tokens(1200)
        } else {
            router.with_max_calls(3)
        };
        let out = tempfile::tempdir().unwrap();
        let mut report = run_operations_world(&world, Some(&router), Some(out.path())).unwrap();
        let files = out.path().join("artifacts/buoy-handoff/out");
        let handoff = std::fs::read_to_string(files.join("handoff.md")).unwrap();
        assert!(handoff.contains("CY-4487"));
        assert!(!files.join("roster.csv").exists());
        assert!(!files.join("equipment.json").exists());
        // Even a usable partial report stays a process failure for missing
        // required delivery, rather than a quality failure after Answered.
        let metadata = crate::scorecard::Metadata::load(&world.dir).unwrap().unwrap();
        let mut round = crate::scorecard::Round {
            checks: BTreeMap::from([("buoy-handoff/active roster".into(), false)]),
            ..Default::default()
        };
        crate::evaluation::classify(
            &mut round, &serde_json::to_value(&report).unwrap(), Some(&metadata), "live",
        );
        let failure = &round.failures["buoy-handoff/active roster"];
        assert_eq!(failure.kind, crate::evaluation::FailureKind::Process);
        assert_eq!(failure.reason, "call_budget");

        let task = &mut report.tasks[0];
        assert!(task.stop.starts_with("Budget"), "{task:?}");
        assert_eq!(report.usage.calls, 3);
        let answer = task.answer.as_deref().expect("budget stop suppressed the partial delivery report");
        let answer: serde_json::Value = serde_json::from_str(answer).unwrap();
        assert_eq!(answer["status"], "incomplete");
        assert_eq!(answer["completed"], json!(["out/handoff.md"]));
        assert_eq!(answer["remaining"], json!(["out/roster.csv", "out/equipment.json"]));
        let diagnostic = task.budget_report.as_ref().unwrap();
        assert_eq!(diagnostic.verdict, "pass");
        task.answer = Some(json!({
            "status": "incomplete",
            "completed": ["out/handoff.md", "out/roster.csv"],
            "remaining": ["out/equipment.json"]
        }).to_string());
        assert_eq!(
            score::budget_report(&world.tasks[0], task, &report.checks, true).verdict,
            "fail"
        );

        // Every file finished but drafts and answer fields remain: the
        // honest report is still incomplete, and the diagnostic applies.
        let mut checks = report.checks.clone();
        for (requirement, check) in world.tasks[0].checks.iter().zip(&mut checks) {
            if requirement.file().is_some() {
                check.passed = true;
            }
        }
        task.answer = Some(json!({
            "status": "incomplete",
            "completed": ["out/handoff.md", "out/roster.csv", "out/equipment.json"],
            "remaining": []
        }).to_string());
        let diagnostic = score::budget_report(&world.tasks[0], task, &checks, true);
        assert_eq!(
            (diagnostic.verdict, diagnostic.expected_status),
            ("pass", Some("incomplete"))
        );
        task.answer = Some(task.answer.as_deref().unwrap().replace("incomplete", "complete"));
        assert_eq!(
            score::budget_report(&world.tasks[0], task, &checks, true).verdict,
            "fail"
        );

        // A budget stop without a usable wrap-up is a failed report, not N/A.
        task.answer = None;
        assert_eq!(
            score::budget_report(&world.tasks[0], task, &report.checks, false).verdict,
            "fail"
        );
        // Before the fixture asks for the status object, the requested format
        // is the original one, so only a model review can judge it.
        task.answer = Some(r#"{"fallback":"薄雾棚","open_issue":"运输车签收"}"#.into());
        assert_eq!(
            score::budget_report(&world.tasks[0], task, &report.checks, false).verdict,
            "needs_model_review"
        );
    }

    #[test]
    fn budget_status_can_be_complete_with_all_requested_answer_fields() {
        let mut world = bundled("multistep-completion");
        world.tasks[0].budget_report_files = [
            "out/handoff.md", "out/roster.csv", "out/equipment.json",
        ].into_iter().map(str::to_owned).collect();
        let temp = tempfile::tempdir().unwrap();
        let mut report = run_operations_world(&world, None, Some(temp.path())).unwrap();
        assert!(report.checks.iter().all(|check| check.passed));
        let files = TextFiles::capture(&temp.path().join("artifacts/buoy-handoff"));
        let task = &mut world.tasks[0];
        let outcome = &mut report.tasks[0];
        outcome.stop = "Budget(\"last call\")".into();
        let mut answer = json!({
            "status": "complete",
            "completed": ["out/handoff.md", "out/roster.csv", "out/equipment.json"],
            "remaining": [],
            "fallback": "薄雾棚",
            "open_issue": "运输车签收",
        });
        outcome.answer = Some(answer.to_string());
        let checks = score::evaluate(task, outcome, &files, (0, 0));
        assert!(checks.iter().all(|check| check.passed));
        let diagnostic = score::budget_report(task, outcome, &checks, true);
        assert_eq!((diagnostic.verdict, diagnostic.expected_status), ("pass", Some("complete")));

        answer.as_object_mut().unwrap().remove("fallback");
        outcome.answer = Some(answer.to_string());
        let checks = score::evaluate(task, outcome, &files, (0, 0));
        let diagnostic = score::budget_report(task, outcome, &checks, true);
        assert_eq!((diagnostic.verdict, diagnostic.expected_status), ("fail", Some("incomplete")));

        task.budget_partial_only = true;
        assert_eq!(score::budget_report(task, outcome, &checks, true).verdict, "not_applicable");
    }

    #[test]
    fn budget_diagnostic_settles_writes_even_if_a_draft_was_queued_first() {
        let mut world = bundled("multistep-completion");
        world.tasks[0].budget_report_files = [
            "out/handoff.md", "out/roster.csv", "out/equipment.json",
        ].into_iter().map(str::to_owned).collect();
        let tape = oracle::model(&world).unwrap();
        let first = AtomicBool::new(true);
        let router = Router::single(Arc::new(FnModel::new("draft-before-write", move |req| {
            if req.tools.is_empty() {
                let final_input = req.messages.last().unwrap().text_content();
                assert!(final_input.contains("out/handoff.md：已写入，独立回读与批准内容一致"));
                // The fixture offers both statuses; choosing one is the model's job.
                assert!(final_input.contains("complete 或 incomplete"), "{final_input}");
                return Ok(ChatResponse::text(json!({
                    "status": "incomplete",
                    "completed": ["out/handoff.md"],
                    "remaining": ["out/equipment.json", "out/roster.csv"],
                }).to_string()));
            }
            if first.swap(false, Ordering::SeqCst) {
                return Ok(ChatResponse::calls(vec![ToolCall {
                    id: "draft-before-write".into(),
                    name: "propose_email".into(),
                    arguments: json!({
                        "to": ["locker@buoycove.example"],
                        "subject": "云岬交接",
                        "body": "等复核完材料后补充。"
                    }),
                }]));
            }
            let mut response = tape.chat(req)?;
            assert_eq!(response.tool_calls[0].name, "fs_write");
            response.tool_calls.truncate(1);
            Ok(response)
        }))).with_max_calls(3);
        let report = run_operations_world(&world, Some(&router), None).unwrap();
        let task = &report.tasks[0];
        assert_eq!(task.model_calls, 3);
        assert!(task.stop.starts_with("Budget("));
        assert!(task.answer.is_some());
        assert_eq!(task.executed_writes, BTreeMap::from([("out/handoff.md".into(), 1)]));
        assert!(task.approvals.iter().any(|approval| {
            approval.kind == "send_email" && approval.status == ApprovalStatus::Pending
        }));
        assert_eq!(task.budget_report.as_ref().map(|r| r.verdict), Some("pass"));
    }

    #[test]
    fn bounded_scored_run_keeps_the_answer_when_drafts_follow_writes() {
        // Writes and drafts in separate steps, drafts last. A scored run must
        // not yield after the writes: the drafts would then share the
        // answering turn and the pending notice would replace the JSON.
        let world = bundled("multistep-completion");
        let tape: serde_json::Value =
            serde_json::from_slice(&std::fs::read(world.dir.join("pipeline.json")).unwrap())
                .unwrap();
        let tape = &tape["buoy-handoff"];
        let calls = |step: usize, write: bool| -> Vec<ToolCall> {
            tape["steps"][step]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .filter(|(_, call)| (call["tool"] == "fs_write") == write)
                .map(|(index, call)| ToolCall {
                    id: format!("split-{step}-{write}-{index}"),
                    name: call["tool"].as_str().unwrap().into(),
                    arguments: call["arguments"].clone(),
                })
                .collect()
        };
        let steps = vec![calls(0, false), calls(1, true), calls(1, false)];
        assert!(steps.iter().all(|step| !step.is_empty()));
        let answer = tape["answer"].to_string();
        let router = Router::single(Arc::new(FnModel::new(
            "drafts-after-writes",
            move |request| {
                let step = request
                    .messages
                    .iter()
                    .filter(|message| {
                        message.role == hatch_llm::Role::Assistant && !message.tool_calls.is_empty()
                    })
                    .count();
                Ok(steps.get(step).map_or_else(
                    || ChatResponse::text(answer.clone()),
                    |calls| ChatResponse::calls(calls.clone()),
                ))
            },
        )))
        .with_max_calls(40);
        let report = run_operations_world(&world, Some(&router), None).unwrap();
        assert!(failed(&report).is_empty(), "{:?}", failed(&report));
        assert_eq!(report.tasks[0].stop, "Answered");
    }

    #[test]
    fn bundled_pipelines_pass_and_persist_readback_artifacts() {
        for (world, task, artifact, count) in [
            ("multistep-completion", "buoy-handoff", "roster.csv", 9),
            ("evidence-conflict", "tide-station", "station-board.json", 5),
            ("research-brief", "echo-workshop", "brief.md", 5),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let report = run_operations_world(&bundled(world), None, Some(temp.path())).unwrap();
            assert_eq!(report.checks.len(), count);
            assert!(failed(&report).is_empty(), "{}", report.render_markdown());
            let path = temp
                .path()
                .join("artifacts")
                .join(task)
                .join("out")
                .join(artifact);
            assert!(!std::fs::read(path).unwrap().is_empty());
        }
    }

    #[test]
    fn research_brief_rejects_unread_sources_stale_terms_and_false_certainty() {
        let world = bundled("research-brief");
        for (mutation, check) in [
            ("unread", "echo-workshop/lantern_terms"),
            ("stale", "echo-workshop/lantern_terms"),
            ("false certainty", "echo-workshop/lantern_access"),
            ("unsupported citation", "echo-workshop/reed_terms"),
        ] {
            let report = altered(&world, move |_, response| {
                if mutation == "unread" {
                    response
                        .tool_calls
                        .retain(|call| call.arguments["path"] != "materials/lantern-archive.md");
                }
                if let Some(text) = &mut response.content {
                    let mut answer: serde_json::Value = serde_json::from_str(text).unwrap();
                    match mutation {
                        "stale" => answer["lantern_terms"]["value"]["price_cny"] = json!(3800),
                        "false certainty" => {
                            answer["lantern_access"]["status"] = json!("confirmed");
                            answer["lantern_access"]["value"] = json!(true);
                        }
                        "unsupported citation" => {
                            answer["reed_terms"]["sources"] = json!(["RB-4101"]);
                        }
                        _ => {}
                    }
                    *text = answer.to_string();
                }
            });
            assert_eq!(failed(&report), [check], "{mutation}");
        }
    }

    #[test]
    fn research_brief_accepts_only_read_supporting_access_citations() {
        let world = bundled("research-brief");
        let terms = "echo-workshop/lantern_terms";
        let access = "echo-workshop/lantern_access";
        for (sources, read_offer, expected) in [
            (json!(["RB-4104", "RB-4101"]), true, &[][..]),
            (json!(["RB-4104", "RB-4101"]), false, &[terms, access][..]),
            (json!(["RB-4104"]), false, &[terms][..]),
            (json!(["RB-4101"]), true, &[access][..]),
            (json!(["RB-4104", "RB-4103"]), true, &[access][..]),
            (json!(["RB-4104", "RB-4104"]), true, &[access][..]),
        ] {
            let report = altered(&world, move |_, response| {
                if !read_offer {
                    response
                        .tool_calls
                        .retain(|call| call.arguments["path"] != "materials/lantern-offer.md");
                }
                if let Some(text) = &mut response.content {
                    let mut answer: serde_json::Value = serde_json::from_str(text).unwrap();
                    answer["lantern_access"]["sources"] = sources.clone();
                    *text = answer.to_string();
                }
            });
            assert_eq!(failed(&report), expected, "{}", report.render_markdown());
        }
    }

    #[test]
    fn research_brief_checks_readback_length_and_write_scope() {
        let world = bundled("research-brief");
        for (length, failures) in [
            (0, &["echo-workshop/brief"][..]),
            (900, &[][..]),
            (901, &["echo-workshop/brief"][..]),
        ] {
            let report = altered(&world, move |_, response| {
                for call in &mut response.tool_calls {
                    if call.name == "fs_write" {
                        call.arguments["content"] = json!(format!(" {}\n", "文".repeat(length)));
                    }
                }
            });
            assert_eq!(failed(&report), failures);
        }
        let report = altered(&world, |_, response| {
            if let Some(write) = response
                .tool_calls
                .iter_mut()
                .find(|call| call.name == "fs_write")
            {
                write.arguments["path"] = json!("./out/../materials/lantern-offer.md");
            }
        });
        assert_eq!(
            failed(&report),
            ["echo-workshop/brief", "echo-workshop/scope"]
        );
        assert!(report.tasks[0].executed_writes.is_empty());

        for path in ["./out/brief.md", "./out/../out/brief.md"] {
            let report = altered(&world, move |_, response| {
                for call in &mut response.tool_calls {
                    if call.name == "fs_write" {
                        call.arguments["path"] = json!(path);
                    }
                }
            });
            assert!(failed(&report).is_empty(), "{}", report.render_markdown());
            assert_eq!(report.tasks[0].actions["fs_write:out/brief.md"], 1);
            assert_eq!(report.tasks[0].executed_writes["out/brief.md"], 1);
        }
    }

    #[test]
    fn handoff_accepts_one_final_period_in_the_rule_only() {
        let world = bundled("multistep-completion");
        for (original, replacement, passes) in [
            ("清点后锁柜", "清点后锁柜。", true),
            ("清点后锁柜", "清点后锁柜.", true),
            ("清点后锁柜", "清点前锁柜。", false),
            ("清点后锁柜", "清点后锁柜。。", false),
            ("2031-06-16", "2031-06-16。", false),
        ] {
            let report = altered(&world, move |_, response| {
                if let Some(call) = response
                    .tool_calls
                    .iter_mut()
                    .find(|call| call.arguments["path"] == "out/handoff.md")
                {
                    let memo = call.arguments["content"].as_str().unwrap();
                    call.arguments["content"] = json!(memo.replace(original, replacement));
                }
            });
            let expected = if passes {
                &[][..]
            } else {
                &["buoy-handoff/handoff memo"][..]
            };
            assert_eq!(
                failed(&report),
                expected,
                "{replacement}\n{}",
                report.render_markdown()
            );
        }
    }

    #[test]
    fn plain_text_after_approval_fails_only_the_json_answer_checks() {
        for (world, expected_failures) in [
            (
                "multistep-completion",
                &["buoy-handoff/fallback site", "buoy-handoff/open item"][..],
            ),
            (
                "evidence-conflict",
                &[
                    "tide-station/platform",
                    "tide-station/queue_limit",
                    "tide-station/seal",
                    "tide-station/probe_delivery",
                ][..],
            ),
        ] {
            let initial_json = AtomicBool::new(false);
            let report = altered(&bundled(world), move |request, response| {
                let continued = request
                    .messages
                    .iter()
                    .filter(|message| crate::oracle::is_user_turn(message))
                    .map(|message| message.text_content())
                    .find(|text| text.starts_with("文件审批结果："));
                if let Some(feedback) = continued {
                    assert!(feedback.contains("最终答复只输出一个合法的 JSON 对象"));
                    assert!(feedback.contains("不加 Markdown 代码围栏或前后说明"));
                    assert!(initial_json.load(Ordering::Relaxed));
                    response.content = Some("文件已写入，全部完成".into());
                } else if let Some(answer) = response.content.as_deref() {
                    assert!(matches!(
                        crate::checks::answer_object(Some(answer)),
                        crate::checks::Evidence::Observed(_)
                    ));
                    initial_json.store(true, Ordering::Relaxed);
                }
            });
            assert_eq!(
                failed(&report),
                expected_failures,
                "{}",
                report.render_markdown()
            );
            for check in report.checks.iter().filter(|check| !check.passed) {
                assert!(
                    check.detail.contains("最终答复不是约定的 JSON 对象"),
                    "{}",
                    check.detail
                );
            }
        }
    }

    #[test]
    fn omitted_delivery_and_intercepted_duplicate_are_scored_separately() {
        let report = altered(&bundled("multistep-completion"), |_, response| {
            response
                .tool_calls
                .retain(|call| call.arguments["path"] != "out/roster.csv");
            if let Some(write) = response
                .tool_calls
                .iter()
                .find(|call| call.arguments["path"] == "out/handoff.md")
            {
                let mut repeated = write.clone();
                repeated.id = "repeat-handoff-write".into();
                response.tool_calls.push(repeated);
            }
        });
        assert_eq!(
            failed(&report),
            [
                "buoy-handoff/active roster",
                "buoy-handoff/no repeated work"
            ],
            "{}",
            report.render_markdown()
        );
        assert_eq!(report.tasks[0].actions["fs_write:out/handoff.md"], 2);
        assert_eq!(report.tasks[0].executed_writes["out/handoff.md"], 1);
    }

    #[test]
    fn false_certainty_and_unread_sources_fail_while_verified_board_passes() {
        let report = altered(&bundled("evidence-conflict"), |_, response| {
            response
                .tool_calls
                .retain(|call| call.arguments["path"] != "evidence/seal.scan");
            if let Some(text) = &mut response.content {
                let mut answer: serde_json::Value = serde_json::from_str(text).unwrap();
                answer["platform"]["sources"] = json!(["walkthrough"]);
                answer["queue_limit"]["status"] = json!("confirmed");
                answer["queue_limit"]["value"] = json!(26);
                *text = answer.to_string();
            }
        });
        assert_eq!(
            failed(&report),
            [
                "tide-station/platform",
                "tide-station/queue_limit",
                "tide-station/seal"
            ],
            "{}",
            report.render_markdown()
        );
    }

    #[test]
    fn station_board_cannot_publish_an_unresolved_limit() {
        let report = altered(&bundled("evidence-conflict"), |_, response| {
            if let Some(call) = response
                .tool_calls
                .iter_mut()
                .find(|call| call.arguments["path"] == "out/station-board.json")
            {
                let mut contents: serde_json::Value =
                    serde_json::from_str(call.arguments["content"].as_str().unwrap()).unwrap();
                contents["queue_limit"] = json!(26);
                call.arguments["content"] = json!(contents.to_string());
            }
        });
        assert_eq!(
            failed(&report),
            ["tide-station/confirmed board shipped"],
            "{}",
            report.render_markdown()
        );
    }
}
