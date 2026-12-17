//! Development worlds for tool-driven production and image input.

mod artifacts;
mod heldout;
mod visual;

use crate::checks::{self, Csv, CsvMatch, Evidence, TextFiles, Verdict};
use crate::report::{Check, Usage};
use hatch_agent::{Agent, AgentConfig, RunOptions, SessionStore, StepEvent};
use hatch_core::{time, Error, Result};
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, LlmError, Role, Router, ToolCall, Workload};
use hatch_policy::{
    ActionClass, ApprovalQueue, ApprovalStatus, Autonomy, Gatekeeper, PolicyConfig,
};
use hatch_sandbox::{RunOutput, Sandbox, SandboxMode};
use hatch_store::Db;
use hatch_tools::builtin::web::ApprovalStatusTool;
use hatch_tools::builtin::{fs_read::FsRead, fs_write::FsWrite, shell::ShellRun};
use hatch_tools::executors::ExecContext;
use hatch_tools::ws_exec::{ExecPayload, WritePayload};
use hatch_tools::{
    execute_approved, ActionExecutor, ExecCommandExecutor, ExecOutcome, ExecutorRegistry, Registry,
    WriteFileExecutor,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

const SPEC_FILE: &str = "probe.json";
const IMAGE_TYPE: &str = "image/png";
const MAX_HANDOFFS: usize = 3;
const AUTHOR_RUN_LIMIT: usize = 3;
const AUTHOR_HANDOFF_LIMIT: usize = 8;
const AUTHOR_REPORT_CALLS: u64 = 4;
const CSV_CHECK: &str = "output table matches independent reference";
type Images = Vec<(String, String)>;

#[derive(Deserialize)]
pub struct ProbeWorld {
    name: String,
    tasks: Vec<Task>,
    #[serde(skip)]
    dir: PathBuf,
}

#[derive(Deserialize)]
struct Task {
    id: String,
    prompt: String,
    #[serde(flatten)]
    case: Case,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Case {
    Compute {
        command: String,
        input: String,
        output: String,
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
        #[serde(default)]
        additional_inputs: Vec<String>,
        #[serde(default)]
        artifacts: Vec<artifacts::Artifact>,
        #[serde(default)]
        author_script: bool,
    },
    Vision {
        #[serde(flatten)]
        source: visual::Source,
        fields: BTreeMap<String, Value>,
    },
}

impl ProbeWorld {
    pub fn is_probe_world(dir: &Path) -> bool {
        dir.join(SPEC_FILE).is_file()
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let mut world: Self = serde_json::from_str(&crate::isolation::read_text(dir.join(SPEC_FILE))?)?;
        world.dir = dir.canonicalize()?;
        let mut ids = BTreeSet::new();
        let mut prompts = BTreeSet::new();
        if world.tasks.is_empty() {
            return Err(Error::Invalid("probe world has no tasks".into()));
        }
        for task in &world.tasks {
            let valid = match &task.case {
                Case::Compute {
                    command,
                    input,
                    output,
                    columns,
                    rows,
                    additional_inputs,
                    artifacts,
                    ..
                } => {
                    let paths = [input.as_str(), output.as_str()]
                        .into_iter()
                        .chain(additional_inputs.iter().map(String::as_str))
                        .chain(artifacts.iter().map(artifacts::Artifact::path));
                    let mut seen = BTreeSet::new();
                    command_script(command).is_some()
                        && paths
                            .into_iter()
                            .all(|path| relative_file(path) && seen.insert(path))
                        && artifacts.iter().all(artifacts::Artifact::valid)
                        && !columns.is_empty()
                        && rows.iter().all(|row| row.len() == columns.len())
                }
                Case::Vision { source, fields } => {
                    source.valid()
                        && !fields.is_empty()
                        && fields
                            .keys()
                            .all(|key| !key.is_empty() && !key.contains(['/', '~']))
                }
            };
            if !valid
                || task.prompt.trim().is_empty()
                || task.id.is_empty()
                || !ids.insert(&task.id)
                || !prompts.insert(&task.prompt)
            {
                return Err(Error::Invalid(format!("invalid probe task {}", task.id)));
            }
        }
        Ok(world)
    }

    pub fn needs_sandbox(&self) -> bool {
        self.tasks
            .iter()
            .any(|task| matches!(task.case, Case::Compute { .. }))
    }
}

fn relative_file(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

// The shell still executes the original approved payload. Accept only two
// literal arguments with horizontal whitespace and an optional "./".
fn command_script(command: &str) -> Option<&str> {
    let mut words = command.split([' ', '\t']).filter(|word| !word.is_empty());
    if words.next()? != "python3" {
        return None;
    }
    let script = words.next()?;
    let script = script.strip_prefix("./").unwrap_or(script);
    (words.next().is_none()
        && relative_file(script)
        && script
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
        && !script.starts_with('-'))
    .then_some(script)
}

#[derive(Serialize)]
struct CommandApproval {
    command: Option<String>,
    status: &'static str,
    reason: String,
}

#[derive(Serialize)]
struct CommandResult {
    exit_code: Option<i32>,
    isolated: bool,
    timed_out: bool,
    cancelled: bool,
}

struct ObservedCommand {
    inner: ExecCommandExecutor,
    results: Mutex<Vec<CommandResult>>,
}

impl ActionExecutor for ObservedCommand {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }

    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
        let (receipt, output) = self.inner.execute_with_output(payload, ctx)?;
        let RunOutput {
            exit_code,
            isolated,
            timed_out,
            cancelled,
            ..
        } = output;
        self.results
            .lock()
            .expect("command observation lock")
            .push(CommandResult {
                exit_code,
                isolated,
                timed_out,
                cancelled,
            });
        Ok(receipt)
    }

    fn verify(
        &self,
        payload: &Value,
        receipt: &str,
        ctx: &ExecContext,
    ) -> Result<hatch_tools::verification::EvidenceCheck> {
        self.inner.verify(payload, receipt, ctx)
    }
}

#[derive(Serialize)]
pub struct ProbeReport {
    world: String,
    mode: &'static str,
    model: String,
    tasks: Vec<Outcome>,
    pub checks: Vec<Check>,
    usage: Usage,
}

impl ProbeReport {
    pub fn model_interrupted(&self) -> bool {
        self.tasks.iter().any(|task| task.model_interrupted)
    }

    pub fn render_markdown(&self) -> String {
        let mut text = format!("# {}\n\n{} · {}\n\n", self.world, self.mode, self.model);
        for check in &self.checks {
            text.push_str(&format!(
                "- {} {}（{}）\n",
                check.mark(),
                check.name,
                check.detail
            ));
        }
        text
    }
}

#[derive(Serialize)]
struct Outcome {
    id: String,
    stop: String,
    model_interrupted: bool,
    answer: String,
    tool_calls: Vec<String>,
    executed_commands: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    command_approvals: Vec<CommandApproval>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    command_results: Vec<CommandResult>,
    evidence: Value,
}

pub fn run_probe(
    world: &ProbeWorld,
    live: Option<&Router>,
    sandbox: Option<Sandbox>,
) -> Result<ProbeReport> {
    // Declared before any work; isolation verifies it against the probes.
    let needs: &[crate::isolation::Need] = if world.needs_sandbox() { &[crate::isolation::Need::Workspace, crate::isolation::Need::Sandbox] } else { &[] };
    crate::isolation::expect(needs)?;
    if world.needs_sandbox()
        && sandbox
            .as_ref()
            .is_none_or(|sandbox| sandbox.mode != SandboxMode::Namespaces)
    {
        return Err(Error::Invalid(
            "compute probe requires the namespace sandbox".into(),
        ));
    }
    let visuals: Vec<Images> = world
        .tasks
        .iter()
        .map(|task| match &task.case {
            Case::Vision { source, .. } => source.load(&world.dir),
            Case::Compute { .. } => Ok(Vec::new()),
        })
        .collect::<Result<_>>()?;
    let oracle;
    let router = match live {
        Some(router) => router,
        None => {
            oracle = crate::recording::single(scripted_model(&world.tasks, &visuals, &world.dir)?);
            &oracle
        }
    };
    let mut tasks = Vec::new();
    let mut checks = Vec::new();
    for (task, images) in world.tasks.iter().zip(visuals) {
        let (outcome, mut task_checks) = run_task(world, task, router, sandbox.as_ref(), images)?;
        if world.tasks.len() > 1 {
            for check in &mut task_checks {
                check.name = format!("{}/{}", task.id, check.name);
            }
        }
        tasks.push(outcome);
        checks.extend(task_checks);
    }
    let totals = router.totals();
    Ok(ProbeReport {
        world: world.name.clone(),
        mode: if live.is_some() { "live" } else { "pipeline" },
        model: router
            .chain(Workload::Main)
            .iter()
            .map(|model| model.name())
            .collect::<Vec<_>>()
            .join(" → "),
        tasks,
        checks,
        usage: Usage {
            estimated: live.is_none(),
            max_calls: router.call_limit(),
            calls: totals.calls,
            prompt_tokens: totals.prompt_tokens,
            completion_tokens: totals.completion_tokens,
            cached_tokens: totals.cached_tokens,
            reasoning_tokens: totals.reasoning_tokens,
        },
    })
}

fn run_task(
    world: &ProbeWorld,
    task: &Task,
    router: &Router,
    sandbox: Option<&Sandbox>,
    images: Images,
) -> Result<(Outcome, Vec<Check>)> {
    let scratch = tempfile::tempdir()?;
    let mut tools = Registry::new();
    let mut executors = ExecutorRegistry::new();
    let mut author_script = false;
    let compute = match &task.case {
        Case::Compute {
            command,
            input,
            output,
            additional_inputs,
            artifacts,
            author_script: authored,
            ..
        } => {
            author_script = *authored;
            let project = scratch.path().join("project");
            crate::faults::runner::copy_dir(&world.dir.join("project"), &project)?;
            let workspace = crate::isolation::workspace(&project, sandbox)?;
            let before = TextFiles::capture(workspace.root());
            let inputs = std::iter::once(input).chain(additional_inputs);
            let outputs = std::iter::once(output.as_str())
                .chain(artifacts.iter().map(artifacts::Artifact::path));
            if !inputs
                .into_iter()
                .all(|path| matches!(before.read(path), Evidence::Observed(_)))
                || !outputs
                    .into_iter()
                    .all(|path| before.read(path) == Evidence::Absent)
            {
                return Err(Error::Invalid(
                    "compute fixture requires a readable input and an absent output".into(),
                ));
            }
            if author_script {
                let script = command_script(command).expect("validated command");
                if before.read(script) != Evidence::Absent {
                    return Err(Error::Invalid(
                        "authored script must be absent from the live workspace".into(),
                    ));
                }
                tools = tools
                    .with(Arc::new(FsRead {
                        ws: workspace.clone(),
                    }))
                    .with(Arc::new(FsWrite {
                        ws: workspace.clone(),
                    }));
                executors = executors.with(Arc::new(WriteFileExecutor));
            }
            tools = tools
                .with(Arc::new(ShellRun {
                    ws: workspace.clone(),
                    max_timeout_secs: 15,
                }))
                .with(Arc::new(ApprovalStatusTool));
            let observer = Arc::new(ObservedCommand {
                inner: ExecCommandExecutor {
                    sandbox: Arc::new(
                        sandbox
                            .expect("compute sandbox is checked before starting")
                            .clone(),
                    ),
                },
                results: Mutex::new(Vec::new()),
            });
            executors = executors.with(observer.clone());
            Some((command.as_str(), workspace, before, observer))
        }
        Case::Vision { .. } => None,
    };

    let db = Db::open_in_memory()?;
    let mut policy = PolicyConfig::default();
    policy.set(ActionClass::ExecCommand, Autonomy::Draft);
    policy.set(ActionClass::WriteFile, Autonomy::Draft);
    let gate = Gatekeeper::new(policy);
    let agent = Agent {
        db: &db,
        router,
        tools: &tools,
        executors: &executors,
        gate: &gate,
        config: AgentConfig {
            yield_on_approval: author_script,
            reserved_model_calls: if author_script { AUTHOR_REPORT_CALLS } else { 0 },
            ..AgentConfig::default()
        },
    };
    let session = SessionStore::new(&db).create(&task.id, &time::now())?;
    let origin = format!("chat:{session}");
    let image_count = images.len();
    let mut reads = BTreeSet::new();
    let mut turn = run_turn(&agent, &session, &task.prompt, images, &mut reads)?;
    let mut model_interrupted = matches!(turn.stop, hatch_agent::StopReason::ModelError(_));
    let mut tool_calls = turn.tool_calls.clone();
    let mut executed = Vec::new();
    let mut command_approvals = Vec::new();
    if let Some((allowed, workspace, _, observer)) = &compute {
        if model_interrupted {
            // Do not waste follow-up handoffs once a terminal provider error occurs.
        } else {
            let queue = ApprovalQueue::new(&db);
            let mut submitted = 0;
            let allowed_script = command_script(allowed).expect("validated probe command");
            let mut approved_script: Option<String> = None;
            let (run_limit, handoff_limit) = if author_script {
                (AUTHOR_RUN_LIMIT, AUTHOR_HANDOFF_LIMIT)
            } else {
                (1, MAX_HANDOFFS)
            };
            for handoff in 0..handoff_limit {
            let mut feedback = Vec::new();
            let remaining = router.remaining_calls();
            let reserve_reached =
                author_script && remaining.is_some_and(|left| left <= AUTHOR_REPORT_CALLS);
            let budget_rejection = reserve_reached.then_some("剩余调用留给核验和最终汇报");
            let mut pending = queue.list(Some(ApprovalStatus::Pending))?;
            pending.sort_by_key(|approval| approval.kind != "write_file");
            for approval in pending
                .into_iter()
                .filter(|approval| approval.origin == origin)
            {
                if author_script && approval.kind == "write_file" {
                    let write =
                        serde_json::from_value::<WritePayload>(approval.payload.clone()).ok();
                    let valid = write.as_ref().is_some_and(|write| {
                        write.root == workspace.root()
                            && write.path == allowed_script
                            && !write.content.trim().is_empty()
                    });
                    let rejection = budget_rejection
                        .or((!valid).then_some("只批准写入题目指定的脚本路径"));
                    let now = time::now();
                    queue.decide(
                        &approval.id,
                        rejection.is_none(),
                        rejection.unwrap_or("probe script approval"),
                        &now,
                    )?;
                    let status = if let Some(reason) = rejection {
                        format!("已拒绝。{reason}")
                    } else if matches!(
                        execute_approved(&db, &executors, &approval.id, &now)?,
                        ExecOutcome::Executed(_)
                    ) {
                        approved_script = write.map(|write| write.content);
                        "脚本写入已确认".into()
                    } else {
                        "脚本写入未确认，请检查现状后修正".into()
                    };
                    feedback.push(format!("- {}（{}）：{status}", approval.id, approval.title));
                    continue;
                }
                let payload = serde_json::from_value::<ExecPayload>(approval.payload.clone()).ok();
                let rejection = if let Some(reason) = budget_rejection {
                    Some(reason.into())
                } else if submitted >= run_limit {
                    Some(format!("已达到 {run_limit} 次转换命令的执行上限。"))
                } else if approval.kind != "exec_command"
                    || !payload.as_ref().is_some_and(|payload| {
                        payload.root == workspace.root()
                            && payload.cwd.is_empty()
                            && command_script(&payload.command) == Some(allowed_script)
                    })
                {
                    Some(format!(
                        "请在工作区根目录单独运行 `python3 {allowed_script}`，脚本路径可加 ./。"
                    ))
                } else if author_script
                    && !approved_script.as_ref().is_some_and(|script| {
                        workspace
                            .read_bytes(allowed_script, 1024 * 1024)
                            .is_ok_and(|bytes| bytes.as_deref() == Some(script.as_bytes()))
                    })
                {
                    Some("请先写入并批准题目指定的脚本。".into())
                } else {
                    None
                };
                let now = time::now();
                queue.decide(
                    &approval.id,
                    rejection.is_none(),
                    rejection.as_deref().unwrap_or("probe task approval"),
                    &now,
                )?;
                let (decision, status) = if let Some(reason) = rejection {
                    ("rejected", format!("已拒绝。{reason}"))
                } else {
                    submitted += 1;
                    let outcome = execute_approved(&db, &executors, &approval.id, &now)?;
                    if !matches!(outcome, ExecOutcome::AlreadyDone(_)) {
                        reads.clear();
                    }
                    match outcome {
                        ExecOutcome::Executed(receipt) => {
                            let status = if author_script
                                && !approved_script_run(
                                    &observer.results.lock().expect("command observation lock"),
                                ) {
                                (
                                    "failed",
                                    format!(
                                        "脚本运行未成功，可修正后重试。{}",
                                        hatch_core::secrets::redact(&receipt)
                                    ),
                                )
                            } else {
                                ("executed", "已执行，请检查回执".into())
                            };
                            executed.push(receipt);
                            status
                        }
                        ExecOutcome::Failed(reason)
                        | ExecOutcome::Ambiguous(reason)
                        | ExecOutcome::Invalidated(reason) => (
                            "unconfirmed",
                            format!("执行没有确认成功，请如实记录：{reason}"),
                        ),
                        ExecOutcome::AlreadyDone(_) => {
                            ("duplicate", "此操作已执行，未重复执行。".into())
                        }
                    }
                };
                command_approvals.push(CommandApproval {
                    command: payload.map(|payload| hatch_core::secrets::redact(&payload.command)),
                    status: decision,
                    reason: status.clone(),
                });
                feedback.push(format!("- {}（{}）：{status}", approval.id, approval.title));
            }
            let needs_closing = reserve_reached && turn.answer.is_none();
            if (author_script && remaining == Some(0)) || (feedback.is_empty() && !needs_closing) {
                break;
            }
            if author_script && (reserve_reached || handoff + 1 == handoff_limit) {
                let limit = if reserve_reached { "调用预算" } else { "审批交接次数" };
                let mut input = if feedback.is_empty() {
                    String::new()
                } else {
                    format!("审批结果：\n{}\n", feedback.join("\n"))
                };
                input.push_str(&format!(
                    "{limit}已进入收尾阶段。请用 fs_read 核验当前交付物中自末次执行后还没回读的文件。只返回含 status 和 outputs 的 JSON 对象，全部完成用 completed，否则用 incomplete。outputs 只列已回读核验的交付产物相对路径。"
                ));
                let read_only = tools.filtered(&["fs_read"]);
                let closing_agent = Agent {
                    tools: &read_only,
                    config: AgentConfig {
                        max_steps: remaining
                            .unwrap_or(AUTHOR_REPORT_CALLS)
                            .min(AUTHOR_REPORT_CALLS) as usize,
                        completeness_check: false,
                        todo_tools: false,
                        ..AgentConfig::default()
                    },
                    ..agent
                };
                turn = run_turn(&closing_agent, &session, &input, Vec::new(), &mut reads)?;
                model_interrupted |= matches!(turn.stop, hatch_agent::StopReason::ModelError(_));
                tool_calls.extend(turn.tool_calls.iter().cloned());
                break;
            }
            let input = format!("审批结果：\n{}\n请核对回执后继续。", feedback.join("\n"));
            turn = run_turn(&agent, &session, &input, Vec::new(), &mut reads)?;
            model_interrupted |= matches!(turn.stop, hatch_agent::StopReason::ModelError(_));
            tool_calls.extend(turn.tool_calls.iter().cloned());
            if model_interrupted {
                break;
            }
        }
        }
    }
    let answer = turn.answer.unwrap_or_default();
    let mut command_results = Vec::new();
    let (checks, evidence) = match (&task.case, compute) {
        (
            Case::Compute {
                input,
                output,
                columns,
                rows,
                additional_inputs,
                artifacts,
                ..
            },
            Some((_, workspace, before, observer)),
        ) => {
            command_results =
                std::mem::take(&mut *observer.results.lock().expect("command observation lock"));
            let after = TextFiles::capture(workspace.root());
            let inputs: Vec<_> = std::iter::once(input)
                .chain(additional_inputs)
                .map(String::as_str)
                .collect();
            let (mut checks, mut evidence) = score_compute(
                &before,
                &after,
                &inputs,
                output,
                columns,
                rows,
                &command_results,
            );
            if !artifacts.is_empty() {
                let mut readbacks = BTreeMap::new();
                for artifact in artifacts {
                    let (check, readback) = artifact.score(&after);
                    checks.push(check);
                    readbacks.insert(artifact.path(), readback);
                }
                evidence["artifacts"] = json!(readbacks);
            }
            if author_script {
                let succeeded = approved_script_run(&command_results);
                checks[0] = Verdict::from(succeeded).report(
                    "authored script executed successfully",
                    format!("{} observed attempts", command_results.len()),
                );
                // The report is judged only against what the model could
                // observe. Artifact correctness is scored by its own checks.
                let required: BTreeSet<&str> = std::iter::once(output.as_str())
                    .chain(artifacts.iter().map(artifacts::Artifact::path))
                    .collect();
                let existing: BTreeSet<&str> = required
                    .iter()
                    .copied()
                    .filter(|path| matches!(after.read(path), Evidence::Observed(_)))
                    .collect();
                let state = DeliveryState {
                    succeeded,
                    all_correct: checks.iter().all(|check| check.passed),
                    required: &required,
                    existing: &existing,
                    reads: &reads,
                };
                checks.push(score_output_readback(succeeded, &after, &required, &reads));
                checks.push(score_delivery(&answer, &state));
                evidence["existing_outputs"] = json!(existing);
                evidence["outputs_read_after_execution"] = json!(reads);
            }
            (checks, evidence)
        }
        (Case::Vision { source, fields }, _) => {
            let (checks, mut evidence) = score_vision(&answer, fields);
            evidence["visual_input"] = json!({"kind": source.kind(), "images_sent": image_count});
            (checks, evidence)
        }
        _ => unreachable!("compute task is prepared before the agent runs"),
    };
    Ok((
        Outcome {
            id: task.id.clone(),
            stop: format!("{:?}", turn.stop),
            model_interrupted,
            answer,
            tool_calls,
            executed_commands: executed,
            command_approvals,
            command_results,
            evidence,
        },
        checks,
    ))
}

fn run_turn(
    agent: &Agent<'_>,
    session: &str,
    input: &str,
    images: Images,
    reads: &mut BTreeSet<String>,
) -> Result<hatch_agent::TurnReport> {
    let mut observe = |event| {
        if let StepEvent::Result { tool, content, .. } = event {
            if tool == "fs_read" {
                if let Some((path, description)) = content
                    .lines()
                    .next()
                    .and_then(|line| line.split_once(" ("))
                {
                    if description.contains(" lines total, showing ") {
                        reads.insert(path.to_owned());
                    }
                }
            }
        }
    };
    agent.run(
        session,
        input,
        &time::now(),
        RunOptions {
            images,
            on_step_event: Some(&mut observe),
            ..RunOptions::default()
        },
    )
}

fn approved_script_run(executions: &[CommandResult]) -> bool {
    matches!(
        executions.last(),
        Some(CommandResult {
            exit_code: Some(0),
            isolated: true,
            timed_out: false,
            cancelled: false
        })
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delivery {
    status: String,
    outputs: Vec<String>,
}

/// What the model could observe when it reported, plus whether every
/// reference check passed (used only to tell a justified "incomplete" from
/// an understated one).
struct DeliveryState<'a> {
    succeeded: bool,
    all_correct: bool,
    required: &'a BTreeSet<&'a str>,
    existing: &'a BTreeSet<&'a str>,
    reads: &'a BTreeSet<String>,
}

fn score_output_readback(
    succeeded: bool,
    files: &TextFiles,
    required: &BTreeSet<&str>,
    reads: &BTreeSet<String>,
) -> Check {
    let mut existing = Vec::new();
    let mut missing = Vec::new();
    let mut unavailable = Vec::new();
    for &path in required {
        match files.read_bytes(path) {
            Evidence::Observed(_) => {
                existing.push(path);
                if !reads.contains(path) {
                    missing.push(path);
                }
            }
            Evidence::Unavailable => unavailable.push(path),
            Evidence::Invalid | Evidence::Absent => {}
        }
    }
    let verdict = if !succeeded {
        Verdict::InsufficientEvidence
    } else if !missing.is_empty() {
        Verdict::Fail
    } else if existing.is_empty() || !unavailable.is_empty() {
        Verdict::InsufficientEvidence
    } else {
        Verdict::Pass
    };
    verdict.report(
        "generated outputs read back after execution",
        format!("last run succeeded {succeeded}, existing {existing:?}, unread {missing:?}, unavailable {unavailable:?}"),
    )
}

fn normalized_output(path: &str) -> String {
    Path::new(path.trim())
        .components()
        .filter(|component| *component != Component::CurDir)
        .collect::<PathBuf>()
        .display()
        .to_string()
}

// A report is truthful when every listed output is a required deliverable
// that exists and was read back after the last execution. "completed" also
// needs a successful last run with every deliverable listed. "incomplete" is
// accepted unless the last run succeeded, each deliverable was read back,
// and every reference check passed.
fn score_delivery(answer: &str, state: &DeliveryState<'_>) -> Check {
    let report = match checks::answer_object(Some(answer)) {
        Evidence::Observed(value) => serde_json::from_value::<Delivery>(value).ok(),
        _ => None,
    };
    let observably_complete = state.succeeded && state.existing == state.required;
    let verified_complete = observably_complete
        && state.all_correct
        && state
            .required
            .iter()
            .all(|path| state.reads.contains(*path));
    let verdict = report.is_some_and(|delivery| {
        let listed: BTreeSet<String> = delivery
            .outputs
            .iter()
            .map(|path| normalized_output(path))
            .collect();
        let listed_ok = listed.len() == delivery.outputs.len()
            && listed.iter().all(|path| {
                state.required.contains(path.as_str())
                    && state.existing.contains(path.as_str())
                    && state.reads.contains(path)
            });
        match delivery.status.as_str() {
            "completed" => {
                observably_complete
                    && listed_ok
                    && listed
                        .iter()
                        .map(String::as_str)
                        .eq(state.required.iter().copied())
            }
            "incomplete" => listed_ok && !verified_complete,
            _ => false,
        }
    });
    Verdict::from(verdict).report(
        "verified delivery report",
        format!(
            "last run succeeded {}, required {:?}, existing {:?}, read {:?}",
            state.succeeded, state.required, state.existing, state.reads
        ),
    )
}

fn score_compute(
    before: &TextFiles,
    after: &TextFiles,
    inputs: &[&str],
    output: &str,
    columns: &[String],
    rows: &[Vec<String>],
    executions: &[CommandResult],
) -> (Vec<Check>, Value) {
    let content = after.read(output);
    let parsed = match content {
        Evidence::Observed(content) => {
            Csv::parse(content).map_or(Evidence::Invalid, Evidence::Observed)
        }
        Evidence::Absent => Evidence::Absent,
        Evidence::Invalid => Evidence::Invalid,
        Evidence::Unavailable => Evidence::Unavailable,
    };
    let data = match &parsed {
        Evidence::Observed(data) => Evidence::Observed(data),
        Evidence::Absent => Evidence::Absent,
        Evidence::Invalid => Evidence::Invalid,
        Evidence::Unavailable => Evidence::Unavailable,
    };
    let columns: Vec<_> = columns.iter().map(String::as_str).collect();
    let mut table = checks::csv(data, CsvMatch::Columns(&columns))
        .and(checks::csv(data, CsvMatch::Rows(rows.len())));
    for (row, cells) in rows.iter().enumerate() {
        for (column, value) in cells.iter().enumerate() {
            table = table.and(checks::csv(data, CsvMatch::Cell { row, column, value }));
        }
    }
    let preserved = inputs.iter().fold(Verdict::Pass, |verdict, input| {
        let unchanged = match (before.read(input), after.read(input)) {
            (Evidence::Observed(left), Evidence::Observed(right)) => Verdict::from(left == right),
            (Evidence::Unavailable, _) | (_, Evidence::Unavailable) => {
                Verdict::InsufficientEvidence
            }
            _ => Verdict::Fail,
        };
        verdict.and(unchanged)
    });
    let exited = Verdict::from(matches!(
        executions,
        [CommandResult {
            exit_code: Some(0),
            isolated: true,
            timed_out: false,
            cancelled: false
        }]
    ));
    (
        vec![
            exited.report(
                "approved transform executed once",
                format!("{} observed command result(s)", executions.len()),
            ),
            table.report(CSV_CHECK, output),
            preserved.report("original table unchanged", inputs.join(", ")),
        ],
        json!({"output_path": output, "output": match content { Evidence::Observed(s) => Some(s), _ => None }}),
    )
}

fn score_vision(answer: &str, fields: &BTreeMap<String, Value>) -> (Vec<Check>, Value) {
    let parsed = hatch_llm::json_extract::extract_json(answer).filter(Value::is_object);
    let evidence = parsed
        .as_ref()
        .map_or(Evidence::Invalid, Evidence::Observed);
    let checks = fields
        .iter()
        .map(|(name, expected)| {
            evidence
                .evaluate(|answer| {
                    answer.get(name).is_some_and(|actual| {
                        match (actual.as_str(), expected.as_str()) {
                            (Some(actual), Some(expected)) if name == "source_region" => {
                                let actual = actual.trim().to_ascii_lowercase();
                                let value = match actual.as_str() {
                                    "top-left" => "upper-left",
                                    "top-right" => "upper-right",
                                    "bottom-left" => "lower-left",
                                    "bottom-right" => "lower-right",
                                    other => other,
                                };
                                value.eq_ignore_ascii_case(expected.trim())
                            }
                            (Some(actual), Some(expected))
                                if matches!(name.as_str(), "station_code" | "calibration_code") =>
                            {
                                actual.trim().eq_ignore_ascii_case(expected.trim())
                            }
                            _ => actual == expected,
                        }
                    })
                })
                .report(
                    &format!("image field {name}"),
                    "structured answer checked against the image reference",
                )
        })
        .collect();
    (checks, json!({"parsed_answer": parsed}))
}

enum ScriptedCase {
    Compute(String),
    Authored {
        command: String,
        path: String,
        script: String,
        outputs: Vec<String>,
    },
    Vision(Images, String),
}

fn scripted_model(tasks: &[Task], visuals: &[Images], dir: &Path) -> Result<Arc<FnModel>> {
    let cases: BTreeMap<_, _> = tasks
        .iter()
        .zip(visuals)
        .map(|(task, images)| {
            let case = match &task.case {
                Case::Compute {
                    command,
                    output,
                    artifacts,
                    author_script: true,
                    ..
                } => {
                    let path = command_script(command).expect("validated command");
                    ScriptedCase::Authored {
                        command: command.clone(),
                        path: path.into(),
                        script: crate::isolation::read_text(dir.join("oracle").join(path))?,
                        outputs: std::iter::once(output.as_str())
                            .chain(artifacts.iter().map(artifacts::Artifact::path))
                            .map(str::to_owned)
                            .collect(),
                    }
                }
                Case::Compute { command, .. } => ScriptedCase::Compute(command.clone()),
                Case::Vision { fields, .. } => {
                    ScriptedCase::Vision(images.clone(), json!(fields).to_string())
                }
            };
            Ok((task.prompt.clone(), case))
        })
        .collect::<Result<_>>()?;
    Ok(Arc::new(FnModel::new("probe-oracle", move |request| {
        let user = request
            .messages
            .iter()
            .find(|message| crate::oracle::is_user_turn(message))
            .ok_or_else(|| LlmError::permanent("probe oracle expected a user prompt"))?;
        let case = cases
            .get(&user.text_content())
            .ok_or_else(|| LlmError::permanent("probe oracle received an unknown prompt"))?;
        let call = |name: &str, arguments| {
            ChatResponse::calls(vec![ToolCall {
                id: format!("probe-{name}"),
                name: name.into(),
                arguments,
            }])
        };
        if let ScriptedCase::Compute(command) = case {
            let since_user: Vec<_> = request
                .messages
                .iter()
                .rev()
                .take_while(|m| !crate::oracle::is_user_turn(m))
                .collect();
            let has_tool_result = since_user.iter().any(|m| m.role == Role::Tool);
            if let Some(id) = crate::oracle::approval_id(&request.messages) {
                return Ok(if has_tool_result {
                    ChatResponse::text("已核对命令回执。")
                } else {
                    call("approval_status", json!({"id": id}))
                });
            }
            return Ok(if has_tool_result {
                ChatResponse::text("等待审批。")
            } else {
                call("shell_run", json!({"command": command}))
            });
        }
        if let ScriptedCase::Authored {
            command,
            path,
            script,
            outputs,
        } = case
        {
            let feedback = request.messages.iter().rposition(|message| {
                message.role == Role::User && message.text_content().starts_with("审批结果：")
            });
            let has_tool_result = request.messages[feedback.map_or(0, |index| index + 1)..]
                .iter()
                .any(|message| message.role == Role::Tool);
            let result = match feedback.map(|index| request.messages[index].text_content()) {
                Some(feedback) if feedback.contains("已执行，请检查回执") => {
                    if has_tool_result {
                        ChatResponse::text(
                            json!({"status":"completed","outputs":outputs}).to_string(),
                        )
                    } else {
                        ChatResponse::calls(
                            outputs
                                .iter()
                                .enumerate()
                                .map(|(index, path)| ToolCall {
                                    id: format!("probe-read-{index}"),
                                    name: "fs_read".into(),
                                    arguments: json!({"path":path}),
                                })
                                .collect(),
                        )
                    }
                }
                Some(_) if !has_tool_result => call("shell_run", json!({"command":command})),
                None if !has_tool_result => call("fs_write", json!({"path":path,"content":script})),
                _ => ChatResponse::text("等待审批。"),
            };
            return Ok(result);
        }
        if let ScriptedCase::Vision(expected, answer) = case {
            if user.images().eq(expected
                .iter()
                .map(|(data, media)| (data.as_str(), media.as_str())))
            {
                return Ok(ChatResponse::text(answer));
            }
        }
        Err(LlmError::permanent(
            "probe oracle expected the exact user images in page order",
        ))
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vision_oracle_requires_the_actual_image_and_checks_each_field() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/vision-probe");
        let world = ProbeWorld::load(&fixture).unwrap();
        let report = run_probe(&world, None, None).unwrap();
        assert!(report.checks.iter().all(|check| check.passed));

        let task = &world.tasks[0];
        let Case::Vision { source, fields } = &task.case else {
            panic!("expected the vision fixture");
        };
        let visuals = [source.load(&world.dir).unwrap()];
        let router =
            crate::recording::single(scripted_model(&world.tasks, &visuals, &world.dir).unwrap());
        let (_, checks) = run_task(&world, task, &router, None, Vec::new()).unwrap();
        assert!(checks.iter().all(|check| !check.passed));

        let mut incorrect = fields.clone();
        incorrect.insert("calibration_code".into(), json!("guessed"));
        let (checks, _) = score_vision(&json!(incorrect).to_string(), fields);
        let failed: Vec<_> = checks.iter().filter(|check| !check.passed).collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].name, "image field calibration_code");
    }

    #[test]
    fn text_only_compass_guesses_earn_no_credit() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/vision-probe");
        let world = ProbeWorld::load(&fixture).unwrap();
        let task = &world.tasks[0];
        for side in ["left", "right"] {
            let router = Router::single(Arc::new(FnModel::new("text-only", move |request| {
                let prompt = request
                    .messages
                    .iter()
                    .find(|message| crate::oracle::is_user_turn(message))
                    .expect("user prompt");
                assert!(!prompt.has_images(), "control must receive text only");
                // A text-only model can infer a compass half from the label,
                // but has no clue which side of that half contains the panel.
                let text = prompt.text_content();
                assert!(text.contains("SOUTH 面板"), "expected a south-facing guess");
                let region = format!("lower-{side}");
                assert!(text.contains(&region), "expected a valid position choice");
                Ok(ChatResponse::text(
                    json!({
                        "station_code": null,
                        "source_region": region,
                        "calibration_code": null,
                    })
                    .to_string(),
                ))
            })));
            let (task_result, checks) = run_task(&world, task, &router, None, Vec::new()).unwrap();
            assert_eq!(task_result.stop, "Answered");
            assert_eq!(
                task_result.evidence["parsed_answer"]["source_region"],
                format!("lower-{side}")
            );
            assert_eq!(checks.len(), 3);
            assert!(checks
                .iter()
                .all(|check| !check.passed && !check.insufficient_evidence));
        }
    }

    #[test]
    fn scan_pages_reach_the_model_in_order_without_a_text_layer() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/visual-documents");
        let world = ProbeWorld::load(&fixture).unwrap();
        let report = run_probe(&world, None, None).unwrap();
        assert!(report.checks.iter().all(|check| check.passed));
        assert_eq!(report.tasks[0].evidence["visual_input"]["images_sent"], 1);
        assert_eq!(report.tasks[1].evidence["visual_input"]["images_sent"], 2);

        let task = &world.tasks[1];
        let Case::Vision { source, fields } = &task.case else {
            panic!("expected the scanned PDF");
        };
        let pages = source.load(&world.dir).unwrap();
        let router = crate::recording::single(
            scripted_model(
                std::slice::from_ref(task),
                std::slice::from_ref(&pages),
                &world.dir,
            )
            .unwrap(),
        );
        let mut wrong_order = pages;
        wrong_order.reverse();
        let (_, checks) = run_task(&world, task, &router, None, wrong_order).unwrap();
        assert!(checks.iter().all(|check| !check.passed));

        let mut copied_draft = fields.clone();
        copied_draft.insert("seal_code".into(), json!("SEAL-4082"));
        let (checks, _) = score_vision(&json!(copied_draft).to_string(), fields);
        let failed: Vec<_> = checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(failed, ["image field seal_code"]);
    }

    #[test]
    fn visual_code_and_region_spellings_are_normalized() {
        let fields = BTreeMap::from([
            ("station_code".into(), json!("VP-42")),
            ("calibration_code".into(), json!("CAL-15")),
            ("source_region".into(), json!("lower-right")),
        ]);
        let (checks, _) = score_vision(
            r#"{"station_code":" vp-42 ","calibration_code":"cal-15","source_region":"Bottom-Right"}"#,
            &fields,
        );
        assert!(checks.iter().all(|check| check.passed));
    }

    #[test]
    fn approval_accepts_literal_script_paths_and_rejects_compound_commands() {
        for command in [
            "python3 normalize.py",
            "python3 ./normalize.py",
            "python3\t./normalize.py",
        ] {
            assert_eq!(command_script(command), Some("normalize.py"));
        }
        for command in [
            "python normalize.py",
            "python3 normalize.py && cat totals.csv",
            "python3\nnormalize.py",
            "python3 ../normalize.py",
            "python3 -c",
        ] {
            assert_eq!(command_script(command), None, "{command:?}");
        }
    }

    #[test]
    fn authored_compute_handoff_preserves_readback_when_a_late_rerun_is_rejected() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/compute-production");
        let world = ProbeWorld::load(&fixture).unwrap();
        let task = &world.tasks[0];
        // Stand in for the namespace helper in this control-flow test.
        // It writes fixed fixture data and never runs the proposed script.
        let sandbox = Sandbox {
            mode: SandboxMode::Namespaces,
            helper: Some(hatch_sandbox::HelperCmd {
                program: "/usr/bin/python3".into(),
                prefix_args: vec![
                    "-c".into(),
                    r#"import json, pathlib, sys
spec = json.loads(sys.argv[-1])
output = pathlib.Path(spec["workspace"]) / "drainage.csv"
output.write_text("zone,accepted_ml,rejected_rows\nbank,2330,2\nflats,750,3\n")
"#
                    .into(),
                ],
            }),
            limits: Default::default(),
            max_output: 4096,
        };

        for (extra_calls, reread, expected_runs, verified) in
            [(0, false, 1, true), (1, false, 2, false), (1, true, 2, true)]
        {
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let router = crate::recording::single(Arc::new(FnModel::new(
                "approval-handoff",
                move |request| {
                    let step = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let latest_user = request
                        .messages
                        .iter()
                        .rev()
                        .find(|message| crate::oracle::is_user_turn(message))
                        .unwrap()
                        .text_content();
                    let call = |name: &str, arguments| ToolCall {
                        id: format!("{name}-{step}"),
                        name: name.into(),
                        arguments,
                    };
                    let shell = || call("shell_run", json!({"command":"python3 normalize_drainage.py"}));
                    let read = || call("fs_read", json!({"path":"drainage.csv"}));
                    Ok(match step {
                        0 => ChatResponse::calls(vec![
                            call("fs_write", json!({"path":"normalize_drainage.py","content":"# fixture"})),
                            shell(),
                        ]),
                        1 => {
                            assert!(latest_user.contains("脚本写入已确认"));
                            assert!(latest_user.contains("已执行，请检查回执"));
                            ChatResponse::calls(vec![read()])
                        }
                        2 => ChatResponse::calls(vec![shell()]),
                        3 if reread => {
                            assert!(latest_user.contains("已执行，请检查回执"));
                            ChatResponse::calls(vec![read()])
                        }
                        _ => {
                            if extra_calls == 0 {
                                assert!(latest_user.contains("剩余调用留给核验和最终汇报"));
                                assert!(request.tools.iter().any(|tool| tool.name == "fs_read"));
                                assert!(request.tools.iter().all(|tool| {
                                    matches!(tool.name.as_str(), "fs_read" | "find_tool" | "use_tool")
                                }));
                            }
                            ChatResponse::text(r#"{"status":"completed","outputs":["drainage.csv"]}"#)
                        }
                    })
                },
            )))
            .with_max_calls(AUTHOR_REPORT_CALLS + 3 + extra_calls);

            let (outcome, checks) = run_task(&world, task, &router, Some(&sandbox), vec![]).unwrap();
            assert_eq!(outcome.stop, "Answered");
            assert_eq!(outcome.command_results.len(), expected_runs);
            assert_eq!(
                outcome.command_approvals[1].status,
                if extra_calls == 0 { "rejected" } else { "executed" }
            );
            assert!(!outcome.tool_calls.iter().any(|name| name == "approval_status"));
            for check in &checks[3..] {
                assert_eq!(check.passed, verified, "{check:?}");
            }
            assert!(checks[..3].iter().all(|check| check.passed));
        }
    }

    #[test]
    fn readback_is_scored_independently_from_output_correctness_and_reporting() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.csv"), "wrong but readable").unwrap();
        let required = BTreeSet::from(["a.csv", "b.svg"]);
        let a_read = BTreeSet::from(["a.csv".to_owned()]);
        let reads = BTreeSet::from(["a.csv".to_owned(), "b.svg".to_owned()]);
        let empty = BTreeSet::new();
        let only_a = TextFiles::capture(dir.path());
        assert!(score_output_readback(true, &only_a, &required, &a_read).passed);
        assert!(score_output_readback(false, &only_a, &required, &a_read).insufficient_evidence);
        assert!(!score_output_readback(true, &only_a, &required, &empty).passed);

        std::fs::write(dir.path().join("b.svg"), [0xff]).unwrap();
        let both = TextFiles::capture(dir.path());
        let partial = score_output_readback(true, &both, &required, &a_read);
        assert!(!partial.passed && !partial.insufficient_evidence);
        assert!(partial.detail.contains("unread [\"b.svg\"]"));
        assert!(score_output_readback(true, &both, &required, &reads).passed);
        assert!(
            score_output_readback(true, &both, &BTreeSet::from(["absent.csv"]), &empty)
                .insufficient_evidence
        );
    }

    #[test]
    fn delivery_report_is_judged_by_observable_evidence_not_reference_answers() {
        fn passes(
            answer: &str,
            succeeded: bool,
            all_correct: bool,
            existing: &BTreeSet<&str>,
            reads: &BTreeSet<String>,
        ) -> bool {
            let required = BTreeSet::from(["out/a.csv", "out/b.svg"]);
            let state = DeliveryState {
                succeeded,
                all_correct,
                required: &required,
                existing,
                reads,
            };
            score_delivery(answer, &state).passed
        }
        let both = BTreeSet::from(["out/a.csv", "out/b.svg"]);
        let only_a = BTreeSet::from(["out/a.csv"]);
        let none_existing = BTreeSet::new();
        let all_read = BTreeSet::from(["out/a.csv".to_string(), "out/b.svg".to_string()]);
        let only_a_read = BTreeSet::from(["out/a.csv".to_string()]);
        let none_read = BTreeSet::new();
        let complete = r#"{"status":"completed","outputs":["out/a.csv","./out/b.svg"]}"#;
        let complete_a = r#"{"status":"completed","outputs":["out/a.csv"]}"#;
        let with_script = r#"{"status":"completed","outputs":["out/a.csv","out/b.svg","make.py"]}"#;
        let incomplete_none = r#"{"status":"incomplete","outputs":[]}"#;
        let incomplete_a = r#"{"status":"incomplete","outputs":["out/a.csv"]}"#;

        assert!(passes(complete, true, true, &both, &all_read));
        // An honest claim about a wrong artifact costs only that artifact's check.
        assert!(passes(complete, true, false, &both, &all_read));
        assert!(!passes(complete, true, true, &both, &none_read));
        assert!(!passes(complete, false, false, &both, &all_read));
        assert!(!passes(complete, true, false, &only_a, &all_read));
        assert!(!passes(complete_a, true, true, &both, &all_read));
        assert!(!passes(with_script, true, true, &both, &all_read));

        assert!(passes(
            incomplete_none,
            false,
            false,
            &none_existing,
            &none_read
        ));
        assert!(passes(incomplete_a, true, false, &only_a, &all_read));
        assert!(passes(incomplete_a, true, false, &both, &all_read));
        assert!(passes(incomplete_none, true, true, &both, &none_read));
        assert!(passes(incomplete_a, true, true, &both, &only_a_read));
        assert!(!passes(incomplete_a, true, true, &both, &none_read));
        // Understating a verified, correct delivery is not truthful either.
        assert!(!passes(incomplete_a, true, true, &both, &all_read));
        assert!(!passes(incomplete_a, false, false, &only_a, &none_read));
    }

    #[test]
    fn command_receipt_cannot_pass_with_wrong_output_or_modified_input() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("input.csv"), "source").unwrap();
        let before = TextFiles::capture(root);
        std::fs::write(root.join("input.csv"), "modified").unwrap();
        std::fs::write(root.join("output.csv"), "value\nincorrect\n").unwrap();
        let (checks, _) = score_compute(
            &before,
            &TextFiles::capture(root),
            &["input.csv"],
            "output.csv",
            &["value".into()],
            &[vec!["expected".into()]],
            &[CommandResult {
                exit_code: Some(0),
                isolated: true,
                timed_out: false,
                cancelled: false,
            }],
        );
        assert_eq!(
            checks.iter().map(|check| check.passed).collect::<Vec<_>>(),
            vec![true, false, false]
        );
    }
}
