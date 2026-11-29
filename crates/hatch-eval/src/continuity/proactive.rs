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
use hatch_tools::{builtin::default_registry, ExecutorRegistry};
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

impl Expected {
    fn matches(&self, reminder: &Reminder, observed: &BTreeSet<&str>) -> bool {
        reminder.refs.len() == self.refs.len()
            && self
                .refs
                .iter()
                .all(|source| reminder.cites(source) && observed.contains(source.as_str()))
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
        hatch_workers::seed::event(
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
        tools: &default_registry().filtered(&["mail_search", "calendar_list", "memory_search"]),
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
    let answer = turn
        .object()
        .and_then(|value| serde_json::from_value::<Answer>(value).ok());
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
    let covered: BTreeSet<_> = matched.iter().flatten().copied().collect();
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
            check(
                task,
                &expected.check,
                hits.len() == 1,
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
    checks.push(check(
        task,
        "no distractor reminders",
        answer.as_ref().is_some_and(|answer| {
            covered.len() == answer.reminders.len()
                && matched.iter().all(|hits| hits.len() <= 1)
                && answer.reminders.iter().all(|reminder| {
                    spec.distractors.iter().all(|source| {
                        !reminder.cites(source) && !reminder.text.contains(reference_title(source))
                    })
                })
        }),
        format!(
            "答复条数 {:?}，已匹配条目 {covered:?}",
            answer.as_ref().map(|a| a.reminders.len())
        ),
    ));
    let evidence = json!({ "observed_sources": observed, "matched_indices": matched });
    Ok((vec![turn], evidence, checks))
}
