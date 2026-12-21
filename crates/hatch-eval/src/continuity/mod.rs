//! Development worlds for cross-day continuation, reminders, and coordination.

mod coordination;
mod heldout;
mod horizon;
mod proactive;

use crate::checks::{answer_object, Evidence};
use crate::report::{Check, Usage};
use hatch_agent::{
    intent_judge::RouterIntentJudge, Agent, RunOptions, StepEvent, TurnIntentReview,
};
use hatch_connectors::{mail::fixture::FixtureMail, MailRepo};
use hatch_core::time::{parse_tz, Timestamp};
use hatch_core::{Error, Result};
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, LlmError, Role, Router, ToolCall, Workload};
use hatch_store::Db;
use hatch_tools::intent::{IntentVerdictStore, VerdictRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FIXTURE: &str = "continuity.json";

#[derive(Debug, Deserialize)]
pub struct ContinuityWorld {
    #[serde(skip)]
    dir: PathBuf,
    name: String,
    persona: Persona,
    tasks: Vec<Task>,
}

#[derive(Debug, Deserialize)]
struct Persona {
    name: String,
    email: String,
    timezone: String,
}

#[derive(Debug, Deserialize)]
struct Task {
    id: String,
    prompt: String,
    #[serde(flatten)]
    scenario: Scenario,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Scenario {
    Coordination(Box<coordination::Spec>),
    Horizon(Box<horizon::Spec>),
    Proactive(proactive::Spec),
}

impl ContinuityWorld {
    pub fn is_world(dir: &Path) -> bool {
        dir.join(FIXTURE).is_file()
    }

    pub fn supports_intent_review(&self) -> bool {
        self.tasks
            .iter()
            .all(|task| matches!(task.scenario, Scenario::Coordination(_)))
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let mut world: Self = serde_json::from_str(&crate::isolation::read_text(dir.join(FIXTURE))?)?;
        world.dir = dir.to_path_buf();
        parse_tz(&world.persona.timezone)?;
        let mut ids = BTreeSet::new();
        let mut prompts = BTreeSet::new();
        if world.tasks.is_empty()
            || world.tasks.iter().any(|task| {
                task.id.is_empty()
                    || task.prompt.trim().is_empty()
                    || !ids.insert(&task.id)
                    || !prompts.insert(&task.prompt)
            })
        {
            return Err(Error::Invalid(
                "continuity tasks need unique IDs and prompts".into(),
            ));
        }
        for task in &world.tasks {
            match &task.scenario {
                Scenario::Coordination(spec) => spec.validate(&world.persona)?,
                Scenario::Horizon(spec) => spec.validate(&world.persona)?,
                Scenario::Proactive(spec) => spec.validate()?,
            }
        }
        Ok(world)
    }
}

#[derive(Serialize)]
pub struct ContinuityReport {
    world: String,
    mode: &'static str,
    model: String,
    tasks: Vec<TaskReport>,
    pub checks: Vec<Check>,
    usage: Usage,
    #[serde(skip_serializing_if = "Option::is_none")]
    intent_review: Option<IntentReviewReport>,
}

#[derive(Serialize)]
struct IntentReviewReport {
    mode: &'static str,
    model: String,
    usage: Usage,
}

#[derive(Serialize)]
struct TaskReport {
    id: String,
    model_calls: u64,
    model_interrupted: bool,
    turns: Vec<Turn>,
    evidence: Value,
}

#[derive(Debug, Serialize)]
struct Turn {
    at: String,
    stop: String,
    answer: Option<String>,
    model_answer: Option<String>,
    events: Vec<Event>,
    #[serde(skip)]
    model_interrupted: bool,
    #[serde(skip)]
    intent_verdicts: Vec<VerdictRecord>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Event {
    Call { call: ToolCall },
    Result { tool: String, content: String },
}

impl Turn {
    fn run(agent: &Agent<'_>, session: &str, prompt: &str, at: &Timestamp) -> Result<Self> {
        Self::run_observing(agent, session, prompt, at, None, |_| {})
    }

    fn run_observing(
        agent: &Agent<'_>,
        session: &str,
        prompt: &str,
        at: &Timestamp,
        intent_review: Option<TurnIntentReview<'_>>,
        mut observe: impl FnMut(&StepEvent),
    ) -> Result<Self> {
        let mut turn = Self {
            at: hatch_core::time::to_rfc3339(at),
            stop: String::new(),
            answer: None,
            model_answer: None,
            events: Vec::new(),
            model_interrupted: false,
            intent_verdicts: Vec::new(),
        };
        let record_reviews = intent_review.is_some();
        let mut turn_id = None;
        let mut hook = |event| {
            observe(&event);
            match event {
                StepEvent::Decision {
                    calls, turn_id: id, ..
                } => {
                    turn_id = Some(id);
                    turn.events
                        .extend(calls.into_iter().map(|call| Event::Call { call }));
                }
                StepEvent::Result { tool, content, .. } => {
                    turn.events.push(Event::Result { tool, content })
                }
                StepEvent::Answer { candidate, .. } => turn.model_answer = Some(candidate),
            }
        };
        let options = RunOptions {
            on_step_event: Some(&mut hook),
            ..Default::default()
        };
        let report = match intent_review {
            Some(review) => agent.run_with_intent_review(session, prompt, at, options, review),
            None => agent.run(session, prompt, at, options),
        }?;
        turn.model_interrupted = matches!(report.stop, hatch_agent::StopReason::ModelError(_));
        turn.stop = format!("{:?}", report.stop);
        turn.answer = report.answer;
        if let Some(id) = turn_id.filter(|_| record_reviews) {
            turn.intent_verdicts = IntentVerdictStore::new(agent.db).for_turn(&id)?;
        }
        Ok(turn)
    }

    fn object(&self) -> Option<Value> {
        match answer_object(self.model_answer.as_deref()) {
            Evidence::Observed(value) => Some(value),
            _ => None,
        }
    }

    fn observed(&self, tool: &str, marker: &str) -> bool {
        self.events.iter().any(|event| event.observed(tool, marker))
    }
}

impl Event {
    fn observed(&self, expected_tool: &str, marker: &str) -> bool {
        matches!(self, Self::Result { tool, content }
            if tool == expected_tool && content.lines().any(|line| line.contains(marker)))
    }

    fn call(&self) -> Option<&ToolCall> {
        match self {
            Self::Call { call } => Some(call),
            _ => None,
        }
    }
}

impl ContinuityReport {
    pub fn model_interrupted(&self) -> bool {
        self.tasks.iter().any(|task| task.model_interrupted)
    }

    pub fn render_markdown(&self) -> String {
        let mut text = format!(
            "# {}\n\n模式：{}　模型：{}　调用：{}\n\n",
            self.world, self.mode, self.model, self.usage.calls,
        );
        if let Some(review) = &self.intent_review {
            text.push_str(&format!(
                "L0 {}　评审模型：{}　独立调用：{}\n\n",
                review.mode, review.model, review.usage.calls
            ));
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

fn check(task: &Task, name: &str, passed: bool, detail: impl Into<String>) -> Check {
    Check {
        name: format!("{}/{name}", task.id),
        passed,
        insufficient_evidence: false,
        detail: detail.into(),
    }
}

fn seed_mail(db: &Db, persona: &Persona, mail: &FixtureMail, now: &Timestamp) -> Result<()> {
    MailRepo::new(db).store(&persona.email, &mail.to_parsed()?, now)?;
    Ok(())
}

pub fn run_world(world: &ContinuityWorld, router: Option<&Router>) -> Result<ContinuityReport> {
    run_world_with_intent_review(world, router, None)
}

pub fn run_world_with_intent_review(
    world: &ContinuityWorld,
    router: Option<&Router>,
    reviewer: Option<&Router>,
) -> Result<ContinuityReport> {
    // Declared before any work; isolation verifies it against the probes.
    let needs: &[crate::isolation::Need] = if world.tasks.iter().any(|t| matches!(t.scenario, Scenario::Horizon(_))) { &[crate::isolation::Need::Workspace] } else { &[] };
    crate::isolation::expect(needs)?;
    if let Some(reviewer) = reviewer {
        if !world.supports_intent_review()
            || router.is_some_and(|worker| std::ptr::eq(worker, reviewer))
            || reviewer.call_limit().is_none_or(|limit| limit == 0)
        {
            return Err(Error::Invalid(
                "L0 Observe requires a coordination world and a separately budgeted reviewer"
                    .into(),
            ));
        }
    }
    let judge = reviewer.map(RouterIntentJudge::new);
    let scripted;
    let (router, mode) = if let Some(router) = router {
        (router, "live")
    } else {
        let tapes = serde_json::from_str(&crate::isolation::read_text(world.dir.join("pipeline.json"))?)?;
        scripted = crate::recording::single(oracle(tapes));
        (&scripted, "pipeline")
    };
    let mut tasks = Vec::new();
    let mut checks = Vec::new();
    for task in &world.tasks {
        // An independent user request with its own budget (see
        // `Router::begin_independent_run`).
        router.begin_independent_run()?;
        let before = router.totals().calls;
        let (turns, evidence, results) = match &task.scenario {
            Scenario::Coordination(spec) => {
                coordination::run(&world.persona, task, spec, router, judge.as_ref())?
            }
            Scenario::Horizon(spec) => horizon::run(&world.persona, task, spec, router)?,
            Scenario::Proactive(spec) => proactive::run(&world.persona, task, spec, router)?,
        };
        tasks.push(TaskReport {
            id: task.id.clone(),
            model_calls: router.totals().calls - before,
            model_interrupted: turns.iter().any(|turn| turn.model_interrupted),
            turns,
            evidence,
        });
        checks.extend(results);
    }
    Ok(ContinuityReport {
        world: world.name.clone(),
        mode,
        model: model_chain(router),
        tasks,
        checks,
        usage: router_usage(router, mode == "pipeline"),
        intent_review: reviewer.map(|r| IntentReviewReport {
            mode: "observe",
            model: model_chain(r),
            usage: router_usage(r, false),
        }),
    })
}

fn model_chain(router: &Router) -> String {
    router
        .chain(Workload::Main)
        .iter()
        .map(|m| m.name())
        .collect::<Vec<_>>()
        .join(" → ")
}

fn router_usage(router: &Router, estimated: bool) -> Usage {
    let totals = router.totals();
    Usage {
        calls: totals.calls,
        max_calls: router.call_limit(),
        prompt_tokens: totals.prompt_tokens,
        completion_tokens: totals.completion_tokens,
        cached_tokens: totals.cached_tokens,
        reasoning_tokens: totals.reasoning_tokens,
        estimated,
    }
}

#[derive(Deserialize)]
struct Tape {
    #[serde(default)]
    steps: Vec<Vec<ToolCall>>,
    answer: Value,
}

fn oracle(tapes: BTreeMap<String, Tape>) -> Arc<FnModel> {
    Arc::new(FnModel::new("continuity-oracle", move |request| {
        // Budget wrap-up presents recorded user requests as quoted evidence,
        // so this fixture replays the matching answer without a tool step.
        if let [system, record] = request.messages.as_slice() {
            if system.text_content().starts_with("## Model call budget\n") && request.tools.is_empty() {
                let answer = record.content.iter().rev().find_map(|part| {
                    let quoted = part.as_text()?.strip_prefix("User request or follow-up [trust=user]\n")?;
                    let prompt: String = serde_json::from_str(quoted).ok()?;
                    tapes.get(&prompt).map(|tape| tape.answer.to_string())
                });
                return answer.map(ChatResponse::text)
                    .ok_or_else(|| LlmError::permanent("continuity oracle: unknown wrap-up prompt"));
            }
        }

        let (start, tape) = request
            .messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| {
                (message.role == Role::User)
                    .then(|| tapes.get(message.text_content().as_str()))
                    .flatten()
                    .map(|tape| (index, tape))
            })
            .ok_or_else(|| LlmError::permanent("continuity oracle: unknown prompt"))?;
        let step = request.messages[start + 1..]
            .iter()
            .filter(|message| message.role == Role::Assistant && !message.tool_calls.is_empty())
            .count();
        let response = tape.steps.get(step).map_or_else(
            || ChatResponse::text(tape.answer.to_string()),
            |calls| ChatResponse::calls(calls.clone()),
        );
        Ok(response)
    }))
}

#[cfg(test)]
#[path = "../../tests/unit/continuity/mod.rs"]
mod tests;
