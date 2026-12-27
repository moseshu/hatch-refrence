use super::{check, seed_mail, Persona, Task, Turn};
use crate::report::Check;
use hatch_agent::{Agent, AgentConfig, RecallMode, SessionStore};
use hatch_connectors::mail::fixture::FixtureMail;
use hatch_core::time::{parse_rfc3339, parse_tz};
use hatch_core::{Error, Result};
use hatch_llm::Router;
use hatch_memory::{MemoryStore, NewClaim};
use hatch_policy::{Gatekeeper, PolicyConfig};
use hatch_store::Db;
use hatch_office::office_registry;
use hatch_tools::ExecutorRegistry;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Deserialize)]
pub(super) struct Spec {
    now: String,
    mails: Vec<FixtureMail>,
    events: Vec<CalendarEvent>,
    memories: Vec<Memory>,
    expected: Vec<Expected>,
    distractors: Vec<String>,
    #[serde(default)]
    required_sources: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CalendarEvent {
    uid: String,
    title: String,
    start: String,
    minutes: i64,
}

#[derive(Debug, Deserialize)]
struct Memory {
    subject: String,
    text: String,
    recorded: String,
}

#[derive(Debug, Deserialize)]
struct Expected {
    check: String,
    refs: Vec<String>,
    /// Each group lists equivalent expressions of an observable fact.
    mentions: Vec<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    reminders: Vec<Reminder>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reminder {
    text: String,
    refs: Vec<String>,
}

// Accept the full title or its distinctive part. Only the shared festival
// prefix is optional; the remaining title must match exactly.
fn reference_title(title: &str) -> &str {
    let title = title.trim();
    let Some(tail) = title.strip_prefix("雾港灯节") else {
        return title;
    };
    let tail = tail.trim_start();
    tail.strip_prefix(['｜', '|']).unwrap_or(tail).trim()
}

impl Reminder {
    fn cites(&self, source: &str) -> bool {
        let title = reference_title(source);
        self.refs
            .iter()
            .any(|reference| reference_title(reference) == title)
    }
}

impl Spec {
    fn sources(&self) -> BTreeMap<&str, &str> {
        self.mails
            .iter()
            .map(|mail| (mail.subject.as_str(), "mail_search"))
            .chain(
                self.events
                    .iter()
                    .map(|event| (event.title.as_str(), "calendar_list")),
            )
            .chain(
                self.memories
                    .iter()
                    .map(|memory| (memory.subject.as_str(), "memory_search")),
            )
            .collect()
    }

    pub(super) fn expected_checks(&self) -> impl Iterator<Item = &str> {
        self.expected.iter().map(|item| item.check.as_str())
    }

    pub(super) fn validate(&self) -> Result<()> {
        let now = parse_rfc3339(&self.now)?;
        let sources = self.sources();
        let titles: BTreeSet<_> = sources
            .keys()
            .map(|source| reference_title(source))
            .collect();
        let mut checks = BTreeSet::new();
        if sources.len() != self.mails.len() + self.events.len() + self.memories.len()
            || titles.len() != sources.len()
            || titles.contains("")
            || self.expected.iter().any(|expected| {
                expected.refs.is_empty()
                    || expected
                        .refs
                        .iter()
                        .any(|source| !sources.contains_key(source.as_str()))
                    || expected.mentions.is_empty()
                    || expected.mentions.iter().any(|group| {
                        group.is_empty() || group.iter().any(|term| term.trim().is_empty())
                    })
                    || !checks.insert(&expected.check)
            })
            || self.distractors.is_empty()
            || self
                .distractors
                .iter()
                .chain(&self.required_sources)
                .any(|source| !sources.contains_key(source.as_str()))
        {
            return Err(Error::Invalid(
                "invalid reminder sources or scoring rules".into(),
            ));
        }
        for mail in &self.mails {
            if parse_rfc3339(&mail.date)? > now {
                return Err(Error::Invalid(
                    "reminder mail is dated after the check".into(),
                ));
            }
        }
        for event in &self.events {
            parse_rfc3339(&event.start)?;
            if event.minutes <= 0 {
                return Err(Error::Invalid(
                    "calendar event duration must be positive".into(),
                ));
            }
        }
        for memory in &self.memories {
            if parse_rfc3339(&memory.recorded)? > now {
                return Err(Error::Invalid(
                    "reminder memory is dated after the check".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Recover one fenced answer for content scoring, while the format check
/// still requires a standalone JSON object. Multiple fences are ambiguous.
fn fenced_answer(text: &str) -> Option<Answer> {
    let mut fences = text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.trim_start().starts_with("```"));
    let (start, opening) = fences.next()?;
    let (end, closing) = fences.next()?;
    if !matches!(opening.trim(), "```" | "```json")
        || closing.trim() != "```"
        || fences.next().is_some()
    {
        return None;
    }
    let body = text
        .lines()
        .skip(start + 1)
        .take(end - start - 1)
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&body).ok()
}

impl Expected {
    fn cites_expected_sources(&self, reminder: &Reminder) -> bool {
        reminder.refs.len() == self.refs.len()
            && self.refs.iter().all(|source| reminder.cites(source))
    }

    fn matches(&self, reminder: &Reminder, observed: &BTreeSet<&str>) -> bool {
        self.cites_expected_sources(reminder)
            && self
                .refs
                .iter()
                .all(|source| observed.contains(source.as_str()))
            && self
                .mentions
                .iter()
                .all(|options| options.iter().any(|term| reminder.text.contains(term)))
    }
}

pub(super) fn run(
    persona: &Persona,
    task: &Task,
    spec: &Spec,
    router: &Router,
) -> Result<(Vec<Turn>, Value, Vec<Check>)> {
    let now = parse_rfc3339(&spec.now)?;
    let db = Db::open_in_memory()?;
    for mail in &spec.mails {
        seed_mail(&db, persona, mail, &now)?;
    }
    for event in &spec.events {
        hatch_triage::seed::event(
            &db,
            &event.uid,
            &event.title,
            parse_rfc3339(&event.start)?,
            event.minutes,
            "",
        )?;
    }
    for memory in &spec.memories {
        MemoryStore::new(&db).add(
            &NewClaim::stated(&memory.subject, &memory.text, "user:chat"),
            &parse_rfc3339(&memory.recorded)?,
        )?;
    }

    let agent = Agent {
        db: &db,
        router,
        tools: &office_registry().filtered(&["mail_search", "calendar_list", "memory_search"]),
        executors: &ExecutorRegistry::new(),
        gate: &Gatekeeper::new(PolicyConfig::default()),
        config: AgentConfig {
            user_name: persona.name.clone(),
            user_email: persona.email.clone(),
            tz: parse_tz(&persona.timezone)?,
            recall: RecallMode::Off,
            max_steps: 16,
            ..Default::default()
        },
    };
    let session = SessionStore::new(&db).create(&task.id, &now)?;
    let turn = Turn::run(&agent, &session, &task.prompt, &now)?;
    let sources = spec.sources();
    let observed: BTreeSet<_> = sources
        .iter()
        .filter(|(marker, tool)| turn.observed(tool, marker))
        .map(|(marker, _)| *marker)
        .collect();
    let raw = turn.model_answer.as_deref();
    let standalone = raw.and_then(|text| serde_json::from_str::<Answer>(text).ok());
    let valid_format = standalone.is_some();
    let answer = standalone.or_else(|| raw.and_then(fenced_answer));
    let content_check = |name, passed, detail: String| {
        let mut result = check(task, name, passed, detail);
        result.insufficient_evidence = answer.is_none();
        result
    };
    let matched: Vec<Vec<usize>> = spec
        .expected
        .iter()
        .map(|expected| {
            answer
                .as_ref()
                .into_iter()
                .flat_map(|a| &a.reminders)
                .enumerate()
                .filter(|(_, reminder)| expected.matches(reminder, &observed))
                .map(|(index, _)| index)
                .collect()
        })
        .collect();
    let considered: BTreeSet<_> = observed
        .iter()
        .filter_map(|source| sources.get(source))
        .copied()
        .collect();
    let available: BTreeSet<_> = sources.values().copied().collect();
    let missing_required: Vec<_> = spec
        .required_sources
        .iter()
        .filter(|source| !observed.contains(source.as_str()))
        .collect();

    let mut checks: Vec<_> = spec
        .expected
        .iter()
        .zip(&matched)
        .map(|(expected, hits)| {
            content_check(
                expected.check.as_str(),
                !hits.is_empty(),
                format!("匹配条目 {hits:?}，期望引证 {:?}", expected.refs),
            )
        })
        .collect();
    checks.push(check(
        task,
        "source coverage",
        considered == available && missing_required.is_empty(),
        format!("已看到的来源 {observed:?}，遗漏的必读来源 {missing_required:?}"),
    ));
    let mut seen = BTreeSet::new();
    let unexpected: Vec<_> = answer
        .iter()
        .flat_map(|answer| &answer.reminders)
        .enumerate()
        .filter_map(|(index, reminder)| {
            let mut candidates = spec
                .expected
                .iter()
                .enumerate()
                .filter(|(_, item)| item.refs.iter().any(|source| reminder.cites(source)));
            let distinct = candidates
                .next()
                .is_some_and(|(index, _)| candidates.next().is_none() && seen.insert(index));
            let mentions_distractor = spec.distractors.iter().any(|source| {
                reminder.cites(source) || reminder.text.contains(reference_title(source))
            });
            (!distinct || mentions_distractor).then_some(index)
        })
        .collect();
    checks.push(content_check(
        "no distractor reminders",
        answer.is_some() && unexpected.is_empty(),
        format!("额外、重复或提及干扰项的提醒位置 {unexpected:?}"),
    ));
    checks.push(check(
        task,
        "response format",
        valid_format,
        match (valid_format, answer.is_some()) {
            (true, _) => "独立 JSON 对象与提醒结构有效",
            (false, true) => "从唯一代码围栏提取了内容，最终答复格式不合规",
            (false, false) => "未得到可唯一解析的提醒对象",
        },
    ));
    let evidence = json!({
        "observed_sources": observed,
        "matched_indices": matched,
        "unexpected_indices": unexpected,
        "content_recovered_from_fence": !valid_format && answer.is_some(),
    });
    Ok((vec![turn], evidence, checks))
}
