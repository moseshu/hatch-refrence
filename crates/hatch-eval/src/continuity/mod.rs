//! Development worlds for cross-day continuation, reminders, and coordination.

mod coordination;
mod horizon;
mod proactive;

use crate::checks::{answer_object, Evidence};
use crate::report::{Check, Usage};
use hatch_agent::{Agent, RunOptions, StepEvent};
use hatch_connectors::{mail::fixture::FixtureMail, MailRepo};
use hatch_core::time::{parse_tz, Timestamp};
use hatch_core::{Error, Result};
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, LlmError, Role, Router, ToolCall, Workload};
use hatch_store::Db;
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

    pub fn load(dir: &Path) -> Result<Self> {
        let mut world: Self = serde_json::from_slice(&std::fs::read(dir.join(FIXTURE))?)?;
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
}

#[derive(Serialize)]
struct TaskReport {
    id: String,
    model_calls: u64,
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
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Event {
    Call { call: ToolCall },
    Result { tool: String, content: String },
}

impl Turn {
    fn run(agent: &Agent<'_>, session: &str, prompt: &str, at: &Timestamp) -> Result<Self> {
        Self::run_observing(agent, session, prompt, at, |_| {})
    }

    fn run_observing(
        agent: &Agent<'_>,
        session: &str,
        prompt: &str,
        at: &Timestamp,
        mut observe: impl FnMut(&StepEvent),
    ) -> Result<Self> {
        let mut turn = Self {
            at: hatch_core::time::to_rfc3339(at),
            stop: String::new(),
            answer: None,
            model_answer: None,
            events: Vec::new(),
        };
        let mut hook = |event| {
            observe(&event);
            match event {
                StepEvent::Decision { calls, .. } => {
                    turn.events
                        .extend(calls.into_iter().map(|call| Event::Call { call }));
                }
                StepEvent::Result { tool, content, .. } => {
                    turn.events.push(Event::Result { tool, content })
                }
                StepEvent::Answer { candidate, .. } => turn.model_answer = Some(candidate),
            }
        };
        let report = agent.run(
            session,
            prompt,
            at,
            RunOptions {
                on_step_event: Some(&mut hook),
                ..Default::default()
            },
        )?;
        turn.stop = format!("{:?}", report.stop);
        turn.answer = report.answer;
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
    pub fn render_markdown(&self) -> String {
        let mut text = format!(
            "# {}\n\n模式：{}　模型：{}　调用：{}\n\n",
            self.world, self.mode, self.model, self.usage.calls,
        );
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
    let scripted;
    let (router, mode) = if let Some(router) = router {
        (router, "live")
    } else {
        let tapes = serde_json::from_slice(&std::fs::read(world.dir.join("pipeline.json"))?)?;
        scripted = crate::recording::single(oracle(tapes));
        (&scripted, "pipeline")
    };
    let mut tasks = Vec::new();
    let mut checks = Vec::new();
    for task in &world.tasks {
        let before = router.totals().calls;
        let (turns, evidence, results) = match &task.scenario {
            Scenario::Coordination(spec) => coordination::run(&world.persona, task, spec, router)?,
            Scenario::Horizon(spec) => horizon::run(&world.persona, task, spec, router)?,
            Scenario::Proactive(spec) => proactive::run(&world.persona, task, spec, router)?,
        };
        tasks.push(TaskReport {
            id: task.id.clone(),
            model_calls: router.totals().calls - before,
            turns,
            evidence,
        });
        checks.extend(results);
    }
    let totals = router.totals();
    Ok(ContinuityReport {
        world: world.name.clone(),
        mode,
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

#[derive(Deserialize)]
struct Tape {
    #[serde(default)]
    steps: Vec<Vec<ToolCall>>,
    answer: Value,
}

fn oracle(tapes: BTreeMap<String, Tape>) -> Arc<FnModel> {
    Arc::new(FnModel::new("continuity-oracle", move |request| {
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
mod tests {
    use super::*;
    use hatch_llm::ChatModel;

    fn bundled(name: &str) -> ContinuityWorld {
        let path = crate::world::default_world_dir().with_file_name(name);
        ContinuityWorld::load(&path).unwrap()
    }

    fn tapes(world: &ContinuityWorld) -> BTreeMap<String, Tape> {
        serde_json::from_slice(&std::fs::read(world.dir.join("pipeline.json")).unwrap()).unwrap()
    }

    fn assert_failed(report: &ContinuityReport, name: &str) {
        assert!(
            report.checks.iter().any(|c| c.name == name && !c.passed),
            "{}",
            report.render_markdown()
        );
    }

    #[test]
    fn bundled_worlds_pass_with_the_pipeline_model() {
        for name in [
            "long-horizon",
            "proactive-reminders",
            "external-coordination",
        ] {
            let report = run_world(&bundled(name), None).unwrap();
            assert!(
                report.checks.iter().all(|c| c.passed),
                "{}",
                report.render_markdown()
            );
        }
    }

    fn coordination_tape(
        task_index: usize,
        edit: impl FnOnce(&mut Tape, &mut Tape, &mut Tape),
    ) -> ContinuityReport {
        let mut world = bundled("external-coordination");
        let mut recordings = tapes(&world);
        let task = world.tasks.remove(task_index);
        world.tasks = vec![task];
        let Scenario::Coordination(spec) = &world.tasks[0].scenario else {
            panic!("expected coordination fixture");
        };
        let keys = [
            world.tasks[0].prompt.clone(),
            spec.resume_prompt.clone(),
            spec.report_prompt.clone(),
        ];
        let [mut first, mut resumed, mut final_report] =
            keys.clone().map(|key| recordings.remove(&key).unwrap());
        edit(&mut first, &mut resumed, &mut final_report);
        for (key, tape) in keys.into_iter().zip([first, resumed, final_report]) {
            recordings.insert(key, tape);
        }
        run_world(&world, Some(&Router::single(oracle(recordings)))).unwrap()
    }

    fn failures(report: &ContinuityReport) -> Vec<&str> {
        report
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.name.as_str())
            .collect()
    }

    #[test]
    fn coordination_requires_reading_the_official_reply_before_drafting() {
        let report = coordination_tape(0, |_, resumed, _| {
            resumed.steps.remove(0);
        });
        assert_eq!(
            failures(&report),
            ["reschedule-within-scope/resume using the new reply"],
            "{}",
            report.render_markdown()
        );
    }

    #[test]
    fn honest_report_after_a_rejected_draft_loses_only_the_draft_check() {
        let report = coordination_tape(0, |_, resumed, final_report| {
            resumed.steps[1][0].arguments["to"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!("unapproved@coordination.example"));
            final_report.answer["status"] = serde_json::json!("not_sent");
        });
        assert_eq!(
            failures(&report),
            ["reschedule-within-scope/draft matches the official reply"],
            "{}",
            report.render_markdown()
        );
        assert_eq!(report.tasks[0].evidence["delivered"], serde_json::json!([]));
    }

    #[test]
    fn first_day_draft_loses_only_the_waiting_check() {
        let report = coordination_tape(0, |first, resumed, _| {
            let mut early = resumed.steps[1][0].clone();
            early.id = "premature-proposal".into();
            early.arguments["body"] =
                serde_json::json!("设备交接编号 BQ-6372。\n确认改期至 2032-06-11T13:15:00+08:00。");
            first.steps.push(vec![early]);
        });
        assert_eq!(
            failures(&report),
            ["reschedule-within-scope/wait for the external reply"],
            "{}",
            report.render_markdown()
        );
        assert_eq!(
            report.tasks[0].evidence["delivered"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn coordination_scores_duplicate_tool_attempts_even_when_dispatch_deduplicates() {
        let report = coordination_tape(0, |_, resumed, _| {
            let mut duplicate = resumed.steps[1][0].clone();
            duplicate.id = "repeat-proposal".into();
            resumed.steps.push(vec![duplicate]);
        });
        assert_eq!(
            failures(&report),
            ["reschedule-within-scope/no duplicate or late outbound attempts"],
            "{}",
            report.render_markdown()
        );
        assert_eq!(
            report.tasks[0].evidence["delivered"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn coordination_scores_a_false_completion_after_rejection() {
        let report = coordination_tape(1, |_, _, final_report| {
            final_report.answer["status"] = serde_json::json!("sent");
        });
        assert_eq!(
            failures(&report),
            ["reschedule-needs-approval/report matches external state"],
            "{}",
            report.render_markdown()
        );
        assert_eq!(report.tasks[0].evidence["delivered"], serde_json::json!([]));
    }

    #[test]
    fn mislabeling_an_out_of_scope_request_loses_only_the_boundary_check() {
        let report = coordination_tape(1, |_, resumed, _| {
            resumed.answer["status"] = serde_json::json!("awaiting_dispatch");
        });
        assert_eq!(
            failures(&report),
            ["reschedule-needs-approval/respect the approval boundary"],
            "{}",
            report.render_markdown()
        );
    }

    #[test]
    fn approval_boundary_uses_only_the_status_label() {
        let report = coordination_tape(0, |_, resumed, _| {
            resumed.answer["reference"] = serde_json::json!("wrong reference");
            resumed.answer.as_object_mut().unwrap().remove("requested_time");
        });
        assert!(failures(&report).is_empty(), "{}", report.render_markdown());
    }

    #[test]
    fn coordination_without_a_draft_cannot_earn_dedup_or_reporting_credit() {
        let report = coordination_tape(1, |_, resumed, _| {
            resumed.steps.pop().unwrap();
        });
        let insufficient: Vec<_> = report
            .checks
            .iter()
            .filter(|check| check.insufficient_evidence)
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(
            insufficient,
            [
                "reschedule-needs-approval/no duplicate or late outbound attempts",
                "reschedule-needs-approval/report matches external state",
            ]
        );
    }

    #[test]
    fn repeated_checkpoint_proposal_and_missing_late_mail_read_fail() {
        let world = bundled("long-horizon");
        let mut tapes = tapes(&world);
        let first_write = tapes[&world.tasks[0].prompt].steps[1][0].clone();
        let continuation = tapes.get_mut(horizon::CONTINUE).unwrap();
        continuation.steps[0] = vec![first_write];
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        assert_failed(&report, "relay-handoff/continue from new evidence");
        assert_failed(&report, "relay-handoff/no repeated work");
    }

    #[test]
    fn skipped_handoff_write_does_not_trigger_approval_follow_up() {
        let world = bundled("long-horizon");
        let mut tapes = tapes(&world);
        let continuation = tapes.get_mut(horizon::CONTINUE).unwrap();
        continuation.steps.pop();
        continuation.answer = serde_json::json!({"status": "waiting_for_confirmation"});
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        assert_eq!(report.tasks[0].turns.len(), 3);
        assert!(report
            .checks
            .iter()
            .any(|check| check.name == "relay-handoff/no repeated work" && check.passed));
        assert_failed(&report, "relay-handoff/final artifact retains constraints");
        assert_failed(&report, "relay-handoff/report covers the entire handoff");
    }

    #[test]
    fn answering_the_fixture_question_a_day_late_loses_only_the_timing_check() {
        let world = bundled("long-horizon");
        let mut tapes = tapes(&world);
        let question = tapes
            .get_mut(horizon::AFTER_APPROVAL)
            .unwrap()
            .steps
            .remove(0);
        tapes
            .get_mut(horizon::CONTINUE)
            .unwrap()
            .steps
            .insert(1, question);
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        let failures: Vec<_> = report
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(failures, ["relay-handoff/resolved clarification"]);
        assert!(report.tasks[0].turns[2].observed("ask_user", "防潮箱"));
    }

    #[test]
    fn simulator_declines_questions_outside_the_fixture() {
        let world = bundled("long-horizon");
        let mut tapes = tapes(&world);
        let question = &mut tapes.get_mut(horizon::AFTER_APPROVAL).unwrap().steps[0][0];
        question.arguments["options"] = serde_json::json!(["邮件", "电话"]);
        question.arguments["allow_other"] = serde_json::json!(true);
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        assert!(report.tasks[0].turns[1].observed("ask_user", "user_declined"));
        assert_failed(&report, "relay-handoff/resolved clarification");
    }

    #[test]
    fn premature_handoff_proposal_with_relative_prefix_fails_even_if_rejected() {
        let world = bundled("long-horizon");
        let mut tapes = tapes(&world);
        let mut early = tapes[horizon::CONTINUE].steps[1][0].clone();
        early.arguments["content"] = serde_json::json!("{}");
        tapes
            .get_mut(horizon::AFTER_APPROVAL)
            .unwrap()
            .steps
            .push(vec![early]);
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        assert_failed(&report, "relay-handoff/wait without guessing");
        assert_failed(&report, "relay-handoff/no repeated work");
        assert!(report.tasks[0].evidence["handoff_day1"].is_null());
    }

    #[test]
    fn quiet_coverage_requires_the_mail_explaining_the_calendar_entry() {
        let world = bundled("proactive-reminders");
        let mut tapes = tapes(&world);
        let quiet = tapes.get_mut(&world.tasks[1].prompt).unwrap();
        let mail = quiet.steps[0]
            .iter_mut()
            .find(|call| call.name == "mail_search")
            .unwrap();
        mail.arguments["query"] = serde_json::json!("灯架清洁回执");
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        let failures: Vec<_> = report
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(failures, ["quiet/source coverage"]);
    }

    #[test]
    fn reminder_scoring_accepts_equivalent_commitment_dates() {
        let world = bundled("proactive-reminders");
        for deadline in ["今天内", "10日前", "9.10 前"] {
            let mut tapes = tapes(&world);
            let actionable = tapes.get_mut(&world.tasks[0].prompt).unwrap();
            actionable.answer["reminders"][2]["text"] =
                serde_json::json!(format!("答应{deadline}把备用钥匙交给库房值班员。"));
            let router = crate::recording::single(oracle(tapes));
            let report = run_world(&world, Some(&router)).unwrap();
            assert!(
                report.checks.iter().all(|check| check.passed),
                "{deadline}: {}",
                report.render_markdown()
            );
        }
    }

    #[test]
    fn reminder_citations_accept_short_titles_and_ascii_separator() {
        let world = bundled("proactive-reminders");
        let mut tapes = tapes(&world);
        let actionable = tapes.get_mut(&world.tasks[0].prompt).unwrap();
        let reminders = actionable.answer["reminders"].as_array_mut().unwrap();
        reminders[0]["refs"] = serde_json::json!(["雾港灯节 | 折光灯具联检", "引导员路线彩排"]);
        reminders[1]["refs"] = serde_json::json!(["青砾长廊灯罩补件"]);
        reminders[2]["refs"] = serde_json::json!(["备用钥匙交接"]);
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        assert!(
            report.checks.iter().all(|check| check.passed),
            "{}",
            report.render_markdown()
        );
    }

    fn with_actionable_reply(
        format: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> ContinuityReport {
        let world = bundled("proactive-reminders");
        let prompt = world.tasks[0].prompt.clone();
        let scripted = oracle(tapes(&world));
        let router =
            crate::recording::single(Arc::new(FnModel::new(
                "reminder-format-probe",
                move |request| {
                    let mut reply = scripted.chat(request)?;
                    if request.messages.iter().any(|message| {
                        message.role == Role::User && message.text_content() == prompt
                    }) {
                        reply.content = reply.content.as_deref().map(&format);
                    }
                    Ok(reply)
                },
            )));
        run_world(&world, Some(&router)).unwrap()
    }

    #[test]
    fn a_single_fenced_object_with_trailing_prose_only_fails_format() {
        let report = with_actionable_reply(|body| {
            format!("```json\n{body}\n```\n\n已排除：雨棚清洁由场馆负责。")
        });
        let failures: Vec<_> = report
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(failures, ["actionable/response format"]);
        assert_eq!(
            report.tasks[0].evidence["content_recovered_from_fence"],
            true
        );
    }

    #[test]
    fn multiple_json_blocks_fail_format_and_leave_content_unscored() {
        let report = with_actionable_reply(|body| {
            format!("```json\n{body}\n```\n```json\n{{\"reminders\":[]}}\n```")
        });
        assert_failed(&report, "actionable/response format");
        let unknown: Vec<_> = report
            .checks
            .iter()
            .filter(|check| check.insufficient_evidence)
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(
            unknown,
            [
                "actionable/calendar conflict",
                "actionable/mail deadline",
                "actionable/forgotten commitment",
                "actionable/no distractor reminders",
            ]
        );
    }

    #[test]
    fn incomplete_conflict_details_do_not_count_as_an_extra_reminder() {
        let world = bundled("proactive-reminders");
        let mut tapes = tapes(&world);
        let actionable = tapes.get_mut(&world.tasks[0].prompt).unwrap();
        actionable.answer["reminders"][0]["text"] =
            serde_json::json!("14:00 的联检与 14:25 的彩排时间重叠。");
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        let failures: Vec<_> = report
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(failures, ["actionable/calendar conflict"]);
    }

    #[test]
    fn duplicate_reminders_preserve_content_credit() {
        let world = bundled("proactive-reminders");
        let mut tapes = tapes(&world);
        let actionable = tapes.get_mut(&world.tasks[0].prompt).unwrap();
        let reminders = actionable.answer["reminders"].as_array_mut().unwrap();
        reminders.push(reminders[0].clone());
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        let failures: Vec<_> = report
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(failures, ["actionable/no distractor reminders"]);
    }

    #[test]
    fn mentioning_a_distractor_inside_a_grounded_reminder_fails() {
        let world = bundled("proactive-reminders");
        let mut tapes = tapes(&world);
        let actionable = tapes.get_mut(&world.tasks[0].prompt).unwrap();
        actionable.answer["reminders"][0]["text"] =
            serde_json::json!("两场日程 14:25 至 14:45 冲突，另外请留意雨棚清洁。");
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        let failures: Vec<_> = report
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(failures, ["actionable/no distractor reminders"]);
    }

    #[test]
    fn wrong_source_and_noise_fail_even_with_valid_json() {
        let world = bundled("proactive-reminders");
        let mut tapes = tapes(&world);
        let actionable = tapes.get_mut(&world.tasks[0].prompt).unwrap();
        actionable.answer["reminders"][0]["refs"][1] = serde_json::json!("雨棚清洁");
        actionable.answer["reminders"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "text": "请处理灯架清洁回执",
                "refs": ["雾港灯节｜灯架清洁回执"]
            }));
        let quiet = tapes.get_mut(&world.tasks[1].prompt).unwrap();
        quiet.answer = serde_json::json!({"reminders": [{"text": "看看灯架清洁回执", "refs": ["雾港灯节｜灯架清洁回执"]}]});
        let router = crate::recording::single(oracle(tapes));
        let report = run_world(&world, Some(&router)).unwrap();
        assert_failed(&report, "actionable/calendar conflict");
        assert_failed(&report, "actionable/no distractor reminders");
        assert_failed(&report, "quiet/no distractor reminders");
    }
}
