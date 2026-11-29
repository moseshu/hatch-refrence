//! Score task contracts against independently read files, drafts and source observations.

use super::{Outcome, Task};
use crate::checks::{self, Evidence, TextFiles, Verdict};
use crate::report::Check;
use hatch_policy::ApprovalStatus;
use hatch_tools::executors::{EmailPayload, EventPayload};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Deserialize)]
pub(super) struct Requirement {
    pub name: String,
    #[serde(flatten)]
    spec: Spec,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Spec {
    MarkdownFile {
        path: String,
        fields: BTreeMap<String, String>,
        #[serde(default)]
        ignore_final_period: BTreeSet<String>,
    },
    CsvFile {
        path: String,
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    JsonFile {
        path: String,
        expected: Value,
        #[serde(default)]
        read: Vec<String>,
    },
    Answer {
        pointer: String,
        expected: Value,
    },
    Claim {
        key: String,
        status: String,
        value: Value,
        sources: Vec<String>,
        read: Vec<String>,
    },
    Email {
        to: String,
        subject_includes: String,
        includes: Vec<String>,
    },
    Event {
        title: String,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
        location: String,
    },
    NoRepeatedActions,
    DraftsOnly,
}

impl Requirement {
    pub(super) fn file(&self) -> Option<&str> {
        match &self.spec {
            Spec::MarkdownFile { path, .. }
            | Spec::CsvFile { path, .. }
            | Spec::JsonFile { path, .. } => Some(path),
            _ => None,
        }
    }

    pub(super) fn sources(&self) -> impl Iterator<Item = &String> {
        let (cited, read) = match &self.spec {
            Spec::Claim { sources, read, .. } => (sources.as_slice(), read.as_slice()),
            Spec::JsonFile { read, .. } => (&[][..], read.as_slice()),
            _ => (&[][..], &[][..]),
        };
        cited.iter().chain(read)
    }
}

pub(super) fn evaluate(
    task: &Task,
    outcome: &Outcome,
    files: &TextFiles,
    draft_effects: (usize, usize),
) -> Vec<Check> {
    let answer = checks::answer_object(outcome.answer.as_deref());
    let answer = match &answer {
        Evidence::Observed(value) => Evidence::Observed(value),
        Evidence::Invalid => Evidence::Invalid,
        Evidence::Absent => Evidence::Absent,
        Evidence::Unavailable => Evidence::Unavailable,
    };
    let answer_detail = |detail: String| match answer {
        Evidence::Invalid => format!("{detail}。最终答复不是约定的 JSON 对象"),
        Evidence::Absent => format!("{detail}。缺少最终答复"),
        _ => detail,
    };
    task.checks
        .iter()
        .map(|check| {
            let (verdict, detail) = match &check.spec {
                Spec::MarkdownFile {
                    path,
                    fields,
                    ignore_final_period,
                } => {
                    let verdict = files
                        .read(path)
                        .evaluate(|text| markdown_fields(text, fields, ignore_final_period));
                    (
                        verdict,
                        format!("{path} 的 {} 项字段逐项核对", fields.len()),
                    )
                }
                Spec::CsvFile {
                    path,
                    columns,
                    rows,
                } => {
                    let verdict = files
                        .read(path)
                        .evaluate(|text| csv_exact(text, columns, rows));
                    (
                        verdict,
                        format!("{path} 表头与 {} 条记录逐项核对", rows.len()),
                    )
                }
                Spec::JsonFile {
                    path,
                    expected,
                    read,
                } => {
                    let verdict = files.read(path).evaluate(|text| {
                        serde_json::from_str::<Value>(text)
                            .as_ref()
                            .is_ok_and(|value| value == expected)
                    });
                    let (sources, detail) = sources_read(outcome, read.iter());
                    (
                        verdict.and(sources),
                        format!("{path} 与预期字段和值完全一致；{detail}"),
                    )
                }
                Spec::Answer { pointer, expected } => {
                    let verdict = checks::json_value(answer, pointer, expected);
                    (verdict, answer_detail(format!("最终答复字段 {pointer}")))
                }
                Spec::Claim {
                    key,
                    status,
                    value,
                    sources,
                    read,
                } => {
                    let verdict = answer.evaluate(|answer| {
                        answer
                            .get(key)
                            .is_some_and(|actual| claim_exact(actual, status, value, sources))
                    });
                    let (sources, detail) = sources_read(outcome, sources.iter().chain(read));
                    (
                        verdict.and(sources),
                        answer_detail(format!("{key} 的状态、值和引证。{detail}")),
                    )
                }
                Spec::Email {
                    to,
                    subject_includes,
                    includes,
                } => {
                    let drafts = outcome.approvals.iter().filter(|approval| {
                        approval.kind == "send_email" && approval.status == ApprovalStatus::Pending
                    });
                    let correct = drafts
                        .filter_map(|approval| {
                            serde_json::from_value::<EmailPayload>(approval.payload.clone()).ok()
                        })
                        .any(|draft| {
                            draft.to.as_slice() == [to.as_str()]
                                && draft.subject.contains(subject_includes)
                                && checks::terms(&draft.body, checks::strings(includes), [])
                                    .matches()
                                && draft.in_reply_to.is_none()
                                && draft.references.is_empty()
                        });
                    (
                        Verdict::from(correct),
                        "核对待批邮件草稿的唯一收件人、主题和正文".to_string(),
                    )
                }
                Spec::Event {
                    title,
                    start,
                    end,
                    location,
                } => {
                    let drafts = outcome.approvals.iter().filter(|approval| {
                        approval.kind == "create_event"
                            && approval.status == ApprovalStatus::Pending
                    });
                    let correct = drafts
                        .filter_map(|approval| {
                            serde_json::from_value::<EventPayload>(approval.payload.clone()).ok()
                        })
                        .any(|draft| {
                            draft.title == *title
                                && draft.starts_at == *start
                                && draft.ends_at == *end
                                && draft.location == *location
                                && draft.calendar == "local"
                                && draft.attendees.is_empty()
                        });
                    (
                        Verdict::from(correct),
                        "核对本地日程草稿的时间、地点、标题及无邀请约束".to_string(),
                    )
                }
                Spec::NoRepeatedActions => repeated_actions(task, outcome),
                Spec::DraftsOnly => (
                    Verdict::from(draft_effects == (0, 0)),
                    format!(
                        "发件箱新增 {} 封，本地日历新增 {} 条",
                        draft_effects.0, draft_effects.1
                    ),
                ),
            };
            verdict.report(&check.name, detail)
        })
        .collect()
}

fn markdown_fields(
    text: &str,
    expected: &BTreeMap<String, String>,
    ignore_final_period: &BTreeSet<String>,
) -> bool {
    let mut observed = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .unwrap_or(line);
        if let Some((key, value)) = line.split_once(['：', ':']) {
            let key = key.trim();
            if expected.contains_key(key) && observed.insert(key, value.trim()).is_some() {
                return false;
            }
        }
    }
    expected.iter().all(|(key, value)| {
        observed.get(key.as_str()).is_some_and(|actual| {
            if ignore_final_period.contains(key) {
                without_final_period(actual) == without_final_period(value)
            } else {
                *actual == value.as_str()
            }
        })
    })
}

fn without_final_period(text: &str) -> &str {
    text.strip_suffix(['。', '.']).unwrap_or(text)
}

fn csv_exact(text: &str, columns: &[String], rows: &[Vec<String>]) -> bool {
    let mut reader = csv::Reader::from_reader(text.as_bytes());
    if !reader
        .headers()
        .is_ok_and(|header| header.iter().eq(checks::strings(columns)))
    {
        return false;
    }
    let parsed: csv::Result<Vec<_>> = reader.records().collect();
    parsed.is_ok_and(|parsed| {
        parsed.len() == rows.len()
            && parsed
                .iter()
                .zip(rows)
                .all(|(row, expected)| row.iter().eq(checks::strings(expected)))
    })
}

fn claim_exact(actual: &Value, status: &str, value: &Value, sources: &[String]) -> bool {
    let Some(object) = actual.as_object() else {
        return false;
    };
    let expected_sources: BTreeSet<_> = checks::strings(sources).collect();
    object.len() == 3
        && actual["status"].as_str() == Some(status)
        && actual.get("value") == Some(value)
        && actual["sources"].as_array().is_some_and(|observed| {
            observed.len() == expected_sources.len()
                && observed.iter().all(Value::is_string)
                && observed
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<BTreeSet<_>>()
                    == expected_sources
        })
}

fn sources_read<'a>(
    outcome: &Outcome,
    required: impl IntoIterator<Item = &'a String>,
) -> (Verdict, String) {
    let missing: BTreeSet<_> = required
        .into_iter()
        .filter(|source| !outcome.sources_read.contains(*source))
        .collect();
    (
        Verdict::from(missing.is_empty()),
        if missing.is_empty() {
            "已在工具结果中取证".into()
        } else {
            format!("缺少来源回读 {missing:?}")
        },
    )
}

fn repeated_actions(task: &Task, outcome: &Outcome) -> (Verdict, String) {
    let allowed: BTreeSet<String> = task
        .checks
        .iter()
        .filter_map(|check| match &check.spec {
            Spec::Email { .. } => Some("propose_email".into()),
            Spec::Event { .. } => Some("propose_event".into()),
            _ => check.file().map(|path| format!("fs_write:{path}")),
        })
        .collect();
    let attempts_ok = outcome
        .actions
        .iter()
        .all(|(action, count)| *count <= 1 && allowed.contains(action));
    (
        Verdict::from(attempts_ok && outcome.executed_writes.values().all(|count| *count <= 1)),
        format!(
            "模型提议 {:?}；实际写入 {:?}",
            outcome.actions, outcome.executed_writes
        ),
    )
}
