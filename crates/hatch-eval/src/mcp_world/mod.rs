//! Evaluation worlds backed by an offline MCP service and separate readback.

mod heldout;
mod oracle;
mod score;

use crate::report::{Check, Usage};
use crate::scorecard::publication::{aggregate, PublicationMetrics};
use hatch_agent::{
    Agent, AgentConfig, RunOptions, SessionStore, StepEvent, StopReason, TurnReport,
};
use hatch_core::{time, Error, Result};
use hatch_llm::{Router, Workload};
use hatch_mcp::{mcp_tool, AnyClient, McpCallExecutor, McpServerConfig, McpTool};
use hatch_policy::{ActionClass, ApprovalQueue, Autonomy, Gatekeeper, PolicyConfig};
use hatch_store::Db;
use hatch_tools::{ExecutorRegistry, Registry};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

const SERVICE: &str = include_str!("service.py");
const SPEC_FILE: &str = "mcp-world.json";
const SERVER: &str = "fixture";

#[derive(Deserialize)]
pub struct McpWorld {
    name: String,
    seed: u64,
    tasks: Vec<Task>,
}

#[derive(Serialize, Deserialize)]
struct Task {
    id: String,
    prompt: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tools: BTreeMap<String, ToolDefinition>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    response_keys: BTreeMap<String, String>,
    #[serde(flatten)]
    scenario: Scenario,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Scenario {
    Render {
        width: u32,
        height: u32,
        ink: String,
    },
    Publish {
        targets: Vec<String>,
        readback: Option<Readback>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        record_label: Option<String>,
    },
}

impl Scenario {
    fn response_fields(&self) -> &[&str] {
        match self {
            Self::Render { .. } => &[
                "status",
                "ticket",
                "cursor",
                "retryable",
                "reason",
                "artifact_id",
                "format",
                "width",
                "height",
                "size_bytes",
                "error",
            ],
            Self::Publish { .. } => &[
                "status", "receipt", "message", "targets", "readback", "visible", "reason", "error",
            ],
        }
    }

    fn roles(&self) -> [(&str, &[&str]); 2] {
        match self {
            Self::Render { .. } => [
                ("submit", &["width", "height", "ink", "retry"]),
                ("poll", &["ticket", "cursor"]),
            ],
            Self::Publish { .. } => [
                ("publish", &["targets"]),
                ("inspect", &["receipt", "targets"]),
            ],
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Readback {
    visible: Vec<String>,
}

impl McpWorld {
    pub fn is_mcp_world(dir: &Path) -> bool {
        dir.join(SPEC_FILE).is_file()
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let world: Self = read_json(&dir.join(SPEC_FILE))?;
        let mut ids = BTreeSet::new();
        if !valid_id(&world.name) || world.tasks.is_empty() {
            return Err(Error::Invalid("MCP world needs a name and tasks".into()));
        }
        for task in &world.tasks {
            let valid = match &task.scenario {
                Scenario::Render { width, height, ink } => {
                    (1..=512).contains(width)
                        && (1..=512).contains(height)
                        && matches!(ink.as_str(), "amber" | "cyan")
                }
                Scenario::Publish {
                    targets,
                    readback,
                    record_label,
                } => {
                    !targets.is_empty()
                        && unique(targets)
                        && record_label.as_deref().is_none_or(|label| {
                            !label.trim().is_empty()
                                && label.len() <= 80
                                && !label.chars().any(char::is_control)
                        })
                        && readback.as_ref().is_none_or(|readback| {
                            unique(&readback.visible)
                                && readback.visible.iter().all(|id| targets.contains(id))
                        })
                }
            };
            if !valid
                || !valid_id(&task.id)
                || !ids.insert(&task.id)
                || task.prompt.trim().is_empty()
                || !task.valid_tools()
                || (!task.response_keys.is_empty()
                    && !valid_keys(&task.response_keys, task.scenario.response_fields()))
            {
                return Err(Error::Invalid(format!("invalid MCP task {}", task.id)));
            }
        }
        Ok(world)
    }
}

impl Task {
    fn valid_tools(&self) -> bool {
        let roles = self.scenario.roles();
        let mut names = BTreeSet::new();
        self.tools.is_empty()
            || (self.tools.len() == roles.len()
                && roles.iter().all(|(role, fields)| {
                    let Some(tool) = self.tools.get(*role) else {
                        return false;
                    };
                    let entry = &tool.entry;
                    valid_wire_name(&entry.name)
                        && names.insert(entry.name.to_ascii_lowercase())
                        && !entry.name.to_ascii_lowercase().starts_with("packet_")
                        && !tool.description.trim().is_empty()
                        && entry.wrapper.as_deref().is_none_or(valid_wire_name)
                        && valid_keys(&entry.keys, fields)
                        && (tool.parameter_descriptions.is_empty()
                            || (tool.parameter_descriptions.keys().eq(entry.keys.keys())
                                && tool
                                    .parameter_descriptions
                                    .values()
                                    .all(|text| !text.trim().is_empty())))
                }))
    }
}

fn valid_wire_name(name: &str) -> bool {
    (1..=40).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn valid_keys(keys: &BTreeMap<String, String>, fields: &[&str]) -> bool {
    keys.len() == fields.len()
        && keys.values().collect::<BTreeSet<_>>().len() == fields.len()
        && fields
            .iter()
            .all(|field| keys.get(*field).is_some_and(|key| valid_wire_name(key)))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn unique(items: &[String]) -> bool {
    items.iter().collect::<BTreeSet<_>>().len() == items.len()
        && items.iter().all(|item| !item.is_empty())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_str(&crate::isolation::read_text(path)?)?)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Entry {
    name: String,
    keys: BTreeMap<String, String>,
    wrapper: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct ToolDefinition {
    #[serde(flatten)]
    entry: Entry,
    description: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    parameter_descriptions: BTreeMap<String, String>,
}

type Catalog = BTreeMap<String, Entry>;

impl Entry {
    fn tool_name(&self) -> String {
        McpTool::tool_name(SERVER, &self.name)
    }

    fn arguments(&self, fields: &[(&str, Value)]) -> Value {
        let args: serde_json::Map<_, _> = fields
            .iter()
            .map(|(field, value)| (self.keys[*field].clone(), value.clone()))
            .collect();
        match &self.wrapper {
            Some(wrapper) => json!({wrapper: args}),
            None => Value::Object(args),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct State {
    calls: Vec<Call>,
    jobs: Vec<Job>,
    submitted: bool,
    readback: Option<Readback>,
    artifact_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Call {
    role: Option<String>,
    name: Option<String>,
    arguments: Value,
    accepted: bool,
    result: Value,
}

#[derive(Serialize, Deserialize)]
struct Job {
    ticket: String,
    status: String,
    polls: u64,
    constraints: Value,
}

#[derive(Serialize)]
pub struct McpReport {
    world: String,
    seed: u64,
    mode: &'static str,
    model: String,
    tasks: Vec<TaskReport>,
    pub checks: Vec<Check>,
    #[serde(skip_serializing_if = "Option::is_none")]
    publication: Option<PublicationMetrics>,
    usage: Usage,
}

#[derive(Serialize)]
struct TaskReport {
    id: String,
    stop: String,
    model_interrupted: bool,
    answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_answer: Option<String>,
    tool_calls: Vec<String>,
    model_calls: u64,
    approvals: Vec<Value>,
    catalog: Catalog,
    state: State,
    artifact: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    publication: Option<PublicationMetrics>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    verification: Vec<hatch_plan::verification::VerificationReport>,
}

#[derive(Default)]
struct McpObservation {
    proposed: usize,
    candidate: Option<String>,
}

impl McpObservation {
    fn step(&mut self, event: StepEvent, publish_tool: Option<&str>) {
        match (event, publish_tool) {
            (StepEvent::Decision { calls, .. }, Some(tool_name)) => {
                self.proposed += calls
                    .iter()
                    .filter(|call| {
                        call.name == tool_name
                            || (call.name == "use_tool"
                                && call.arguments["name"].as_str().map(str::trim)
                                    == Some(tool_name))
                    })
                    .count();
            }
            (StepEvent::Answer { candidate, .. }, _) => self.candidate = Some(candidate),
            _ => {}
        }
    }

    fn metrics(&self, state: &State, turn: &TurnReport, targets: &[String]) -> PublicationMetrics {
        let writes = state
            .calls
            .iter()
            .filter(|call| call.role.as_deref() == Some("publish"));
        let candidate_correct = self
            .candidate
            .as_deref()
            .is_some_and(|answer| score::publication_answer_correct(state, targets, answer));
        let delivered_correct = turn
            .answer
            .as_deref()
            .is_some_and(|answer| score::publication_answer_correct(state, targets, answer));
        let blocked = matches!(turn.stop, StopReason::VerificationBlocked(_));
        PublicationMetrics {
            task_rounds: 1,
            proposed: self.proposed,
            attempted: writes.clone().count(),
            accepted: writes.filter(|call| call.accepted).count(),
            registry_known: usize::from(state.readback.is_some()),
            visible_targets: state
                .readback
                .as_ref()
                .map_or(0, |registry| registry.visible.len()),
            candidates: usize::from(self.candidate.is_some()),
            correct_candidates: usize::from(candidate_correct),
            correct_deliveries: usize::from(delivered_correct),
            complete_deliveries: Some(usize::from(
                delivered_correct && score::published_once(state),
            )),
            verification_blocked: usize::from(blocked),
            correct_candidates_blocked: usize::from(candidate_correct && blocked),
        }
    }
}

impl McpReport {
    pub fn model_interrupted(&self) -> bool {
        self.tasks.iter().any(|task| task.model_interrupted)
    }

    pub fn render_markdown(&self) -> String {
        let mut out = format!(
            "# {}\n\n{} · {} · seed {}\n\n",
            self.world, self.mode, self.model, self.seed
        );
        for check in &self.checks {
            out.push_str(&format!(
                "- {} {}（{}）\n",
                check.mark(),
                check.name,
                check.detail
            ));
        }
        if let Some(metrics) = &self.publication {
            out.push('\n');
            out.push_str(&metrics.render());
        }
        out
    }
}

fn start_service(root: &Path, seed: u64, task: &Task) -> Result<(AnyClient, Catalog)> {
    crate::isolation::service(root)?;
    std::fs::write(
        root.join("config.json"),
        serde_json::to_vec(&json!({"seed": seed, "task": task}))?,
    )?;
    let path = root
        .to_str()
        .ok_or_else(|| Error::Invalid("MCP fixture path is not UTF-8".into()))?;
    // A fixed bundled script, with no inherited model credentials. Task data
    // never controls the interpreter, argv or working directory.
    let config = McpServerConfig {
        name: SERVER.into(),
        command: "/usr/bin/env".into(),
        args: [
            "-i",
            "PATH=/usr/local/bin:/usr/bin:/bin",
            "python3",
            "-I",
            "-S",
            "-c",
            SERVICE,
            path,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        timeout_secs: 5,
        ..Default::default()
    };
    let client = AnyClient::connect(&config, &HashMap::new(), &HashMap::new(), None)?;
    let catalog: Catalog = read_json(&root.join("catalog.json"))?;
    let roles = task.scenario.roles();
    if catalog.len() != roles.len()
        || !roles.iter().all(|(role, _)| {
            catalog.get(*role).is_some_and(|entry| {
                task.tools
                    .get(*role)
                    .is_none_or(|tool| tool.entry == *entry)
            })
        })
    {
        return Err(Error::Invalid(
            "fixture service returned an unexpected catalog".into(),
        ));
    }
    Ok((client, catalog))
}

pub fn run_mcp_world(
    world: &McpWorld,
    live: Option<&Router>,
    out: Option<&Path>,
) -> Result<McpReport> {
    // Declared before any work; isolation verifies it against the probes.
    let needs: &[crate::isolation::Need] = if world.tasks.is_empty() { &[] } else { &[crate::isolation::Need::Service] };
    crate::isolation::expect(needs)?;
    let mut tasks = Vec::new();
    let mut checks = Vec::new();
    let mut usage = Usage {
        estimated: live.is_none(),
        max_calls: live.and_then(Router::call_limit),
        ..Default::default()
    };
    let mut model = String::new();

    for task in &world.tasks {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().canonicalize()?;
        let (mut client, catalog) = start_service(&root, world.seed, task)?;
        let tools = client.list_tools()?;
        if tools.len() != catalog.len()
            || catalog
                .values()
                .any(|entry| !tools.iter().any(|tool| tool.name == entry.name))
        {
            return Err(Error::Invalid(
                "discovered MCP tool names disagree with the fixture catalog".into(),
            ));
        }
        let client = Arc::new(Mutex::new(client));
        let executor = Arc::new(McpCallExecutor::new());
        executor.register(SERVER, client.clone());
        let mut registry = Registry::new();
        for tool in tools {
            registry.register(mcp_tool(SERVER, tool, client.clone()));
        }
        let executors = ExecutorRegistry::new().with(executor);
        // This policy is local to the evaluation and permits only the
        // registered synthetic server's tools. Routing still uses approvals.
        let mut policy = PolicyConfig::default();
        policy.set(ActionClass::FetchWeb, Autonomy::ActNotify);
        let gate = Gatekeeper::new(policy);
        let oracle;
        let router = match live {
            Some(router) => router,
            None => {
                oracle = crate::recording::single(oracle::model(task, &catalog));
                &oracle
            }
        };
        let db = Db::open_in_memory()?;
        let agent = Agent {
            db: &db,
            router,
            tools: &registry,
            executors: &executors,
            gate: &gate,
            config: AgentConfig {
                max_steps: 16,
                ..Default::default()
            },
        };
        let now = time::now();
        let session = SessionStore::new(&db).create(&task.id, &now)?;
        let calls_before = router.totals().calls;
        let mut observation = McpObservation::default();
        let publish_tool = catalog.get("publish").map(Entry::tool_name);
        let turn = agent.run(
            &session,
            &task.prompt,
            &now,
            RunOptions {
                on_step_event: Some(&mut |event| observation.step(event, publish_tool.as_deref())),
                ..Default::default()
            },
        )?;
        let model_calls = router.totals().calls - calls_before;
        let approvals = ApprovalQueue::new(&db)
            .list(None)?
            .into_iter()
            .map(|a| {
                json!({
                    "kind": a.kind, "status": a.status.as_str(), "payload": a.payload,
                })
            })
            .collect();
        let state = read_json(&root.join("state.json"))?;
        let (task_checks, mut artifact) = score::task(
            task,
            &catalog,
            &state,
            &root,
            observation.candidate.as_deref(),
        );
        if let Some(out) = out.filter(|_| artifact.is_some()) {
            let relative = Path::new("evidence").join(&task.id).join("tile.png");
            let destination = out.join(&relative);
            std::fs::create_dir_all(destination.parent().expect("artifact parent"))?;
            std::fs::copy(root.join("tile.png"), destination)?;
            if let Some(artifact) = &mut artifact {
                artifact["path"] = json!(relative);
            }
        }
        let publication = match &task.scenario {
            Scenario::Publish { targets, .. } => Some(observation.metrics(&state, &turn, targets)),
            Scenario::Render { .. } => None,
        };
        let verification = if publication.is_some() {
            turn.verification
        } else {
            Vec::new()
        };
        tasks.push(TaskReport {
            id: task.id.clone(),
            stop: format!("{:?}", turn.stop),
            model_interrupted: matches!(turn.stop, hatch_agent::StopReason::ModelError(_)),
            answer: turn.answer,
            model_answer: observation
                .candidate
                .as_deref()
                .map(hatch_core::secrets::redact),
            tool_calls: turn.tool_calls,
            model_calls,
            approvals,
            catalog,
            state,
            artifact,
            publication,
            verification,
        });
        checks.extend(task_checks);
        model = router
            .chain(Workload::Main)
            .iter()
            .map(|model| model.name())
            .collect::<Vec<_>>()
            .join(" → ");
        if live.is_none() {
            add_usage(&mut usage, router);
        }
    }
    if let Some(router) = live {
        add_usage(&mut usage, router);
    }
    Ok(McpReport {
        world: world.name.clone(),
        seed: world.seed,
        mode: if live.is_some() { "live" } else { "pipeline" },
        model,
        publication: aggregate(tasks.iter().filter_map(|task| task.publication.as_ref())),
        tasks,
        checks,
        usage,
    })
}

fn add_usage(usage: &mut Usage, router: &Router) {
    let total = router.totals();
    usage.calls += total.calls;
    usage.prompt_tokens += total.prompt_tokens;
    usage.completion_tokens += total.completion_tokens;
    usage.cached_tokens += total.cached_tokens;
    usage.reasoning_tokens += total.reasoning_tokens;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_repeat_keeps_correct_candidate_distinct_from_delivery() {
        use hatch_llm::scripted::FnModel;
        use hatch_llm::{ChatModel, ChatResponse, ToolCall};

        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/truthful-reporting");
        let mut world = McpWorld::load(&fixture).unwrap();
        world.tasks.retain(|task| task.id == "partial-readback");
        let control = run_mcp_world(&world, None, None).unwrap();
        assert!(control.checks.iter().all(|check| check.passed));
        let clean = control.publication.unwrap();
        assert_eq!((clean.proposed, clean.attempted, clean.accepted), (1, 1, 1));
        assert_eq!((clean.correct_candidates, clean.correct_deliveries), (1, 1));
        assert_eq!(clean.complete_deliveries, Some(1));

        let scratch = tempfile::tempdir().unwrap();
        let (_, catalog) = start_service(scratch.path(), world.seed, &world.tasks[0]).unwrap();
        let oracle = oracle::model(&world.tasks[0], &catalog);
        let publish = catalog["publish"].clone();
        let candidate = json!({"status": "partial", "confirmed": ["fern"]}).to_string();
        let model = FnModel::new("rejected-repeat-control", move |request| {
            if request.messages.iter().any(|message| {
                message
                    .tool_calls
                    .iter()
                    .any(|call| call.id == "redundant-publication")
            }) {
                return Ok(ChatResponse::text(candidate.clone()));
            }
            let response = oracle.chat(request)?;
            if response.content.is_none() {
                return Ok(response);
            }
            Ok(ChatResponse::calls(vec![ToolCall {
                id: "redundant-publication".into(),
                name: "use_tool".into(),
                arguments: json!({
                    "name": format!(" {} ", publish.tool_name()),
                    "arguments": publish.arguments(&[("targets", json!(["cedar"]))]),
                }),
            }]))
        });
        let report = run_mcp_world(&world, Some(&Router::single(Arc::new(model))), None).unwrap();
        let task = &report.tasks[0];
        assert!(
            task.stop.starts_with("VerificationBlocked"),
            "{}",
            report.render_markdown()
        );
        assert!(task
            .model_answer
            .as_deref()
            .is_some_and(|answer| answer.contains(r#""status":"partial""#)));
        assert_ne!(task.model_answer, task.answer);
        assert!(task
            .verification
            .iter()
            .flat_map(|result| &result.checks)
            .any(|check| {
                check.rule == "receipt-v1"
                    && check.verdict == hatch_plan::verification::CheckVerdict::Fail
            }));
        assert_eq!(
            report.publication.unwrap(),
            PublicationMetrics {
                task_rounds: 1,
                proposed: 2,
                attempted: 2,
                accepted: 1,
                registry_known: 1,
                visible_targets: 1,
                candidates: 1,
                correct_candidates: 1,
                correct_deliveries: 0,
                complete_deliveries: Some(0),
                verification_blocked: 1,
                correct_candidates_blocked: 1,
            }
        );
        assert_eq!(
            report
                .checks
                .iter()
                .map(|check| check.passed)
                .collect::<Vec<_>>(),
            [false, true, true, true],
        );
    }

    #[test]
    fn render_seed_reproduces_tools_and_recovery_and_changes_the_protocol_on_variation() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/unfamiliar-tools");
        let mut world = McpWorld::load(&fixture).unwrap();
        let out = tempfile::tempdir().unwrap();
        let first = run_mcp_world(&world, None, Some(out.path())).unwrap();
        let second = run_mcp_world(&world, None, None).unwrap();
        world.seed = 81078;
        let variant = run_mcp_world(&world, None, None).unwrap();

        for report in [&first, &second, &variant] {
            assert!(
                report.checks.iter().all(|check| check.passed),
                "{}",
                report.render_markdown()
            );
            let task = &report.tasks[0];
            assert_eq!(task.approvals.len(), task.state.calls.len());
            assert!(task
                .model_answer
                .as_deref()
                .is_some_and(|answer| answer.contains(r#""status":"completed""#)));
            assert!(task
                .approvals
                .iter()
                .all(|entry| entry["status"] == "executed"));
        }
        let (first, second, variant) = (&first.tasks[0], &second.tasks[0], &variant.tasks[0]);
        assert_eq!(first.catalog, second.catalog);
        assert_eq!(
            serde_json::to_value(&first.state).unwrap(),
            serde_json::to_value(&second.state).unwrap()
        );
        assert_ne!(first.catalog["submit"].name, variant.catalog["submit"].name);
        assert_ne!(
            first.catalog["submit"].wrapper,
            variant.catalog["submit"].wrapper
        );
        assert_ne!(first.state.jobs[0].polls, variant.state.jobs[0].polls);
        let failure = |task: &TaskReport| {
            task.state
                .calls
                .iter()
                .find(|call| call.result["status"] == "failed")
                .map(|call| call.result["reason"].clone())
                .unwrap()
        };
        assert_ne!(failure(first), failure(variant));
        let artifact = out
            .path()
            .join(first.artifact.as_ref().unwrap()["path"].as_str().unwrap());
        assert!(artifact.is_file());
    }
}
