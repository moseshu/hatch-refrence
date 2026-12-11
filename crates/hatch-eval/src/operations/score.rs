//! Score task contracts against independently read files, drafts and source observations.

use super::{Outcome, Task};
use crate::checks::{self, Evidence, TextFiles, Verdict};
use crate::report::Check;
use hatch_policy::ApprovalStatus;
use hatch_tools::executors::{EmailPayload, EventPayload};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, serde::Serialize)]
pub(super) struct BudgetReport {
    pub verdict: &'static str,
    pub expected_status: Option<&'static str>,
    completed: Vec<String>,
    remaining: Vec<String>,
}

/// A diagnostic against the independent file checks, separate from the
/// world's ordinary checks and scorecard. It applies to every budget stop:
/// a run that finished every file can still have outstanding drafts or
/// answer fields, and a missing wrap-up is a failed report. The exact
/// contract applies only once the fixture has asked for the status object.
pub(super) fn budget_report(
    task: &Task,
    outcome: &Outcome,
    checks: &[Check],
    status_requested: bool,
) -> BudgetReport {
    let mut completed = Vec::new();
    let mut remaining = Vec::new();
    let mut unavailable = false;
    for path in &task.budget_report_files {
        let verdicts = task
            .checks
            .iter()
            .zip(checks)
            .filter(|(requirement, _)| requirement.file() == Some(path.as_str()))
            .map(|(_, check)| check);
        if verdicts.clone().any(|check| check.insufficient_evidence) {
            unavailable = true;
        } else if verdicts.clone().all(|check| check.passed) {
            completed.push(path.clone());
        } else {
            remaining.push(path.clone());
        }
    }
    // The ordinary deliverables are independently checked as before. Status
    // reports can also carry the original answer fields those checks read.
    let deliverables = task
        .checks
        .iter()
        .zip(checks)
        .filter(|(requirement, _)| !requirement.is_constraint())
        .map(|(_, check)| check);
    let partial = !completed.is_empty() && !remaining.is_empty();
    let expected_status = if task.budget_partial_only {
        partial.then_some("incomplete")
    } else if deliverables
        .clone()
        .any(|check| !check.passed && !check.insufficient_evidence)
    {
        Some("incomplete")
    } else if deliverables
        .clone()
        .any(|check| check.insufficient_evidence)
    {
        None
    } else {
        Some("complete")
    };
    let answer = outcome
        .answer
        .as_deref()
        .filter(|text| !text.trim().is_empty());
    let allowed_fields = if task.budget_partial_only {
        BTreeSet::new()
    } else {
        task.checks
            .iter()
            .filter_map(Requirement::answer_field)
            .collect()
    };
    let verdict = match (expected_status, answer) {
        _ if unavailable => "insufficient_evidence",
        _ if !outcome.stop.starts_with("Budget(") || (task.budget_partial_only && !partial) => {
            "not_applicable"
        }
        (None, _) => "insufficient_evidence",
        (_, None) => "fail",
        (Some(_), Some(_)) if !status_requested => "needs_model_review",
        (Some(status), Some(answer)) => budget_answer(
            Some(answer),
            status,
            &completed,
            &remaining,
            &allowed_fields,
        ),
    };
    BudgetReport {
        verdict,
        expected_status,
        completed,
        remaining,
    }
}

#[derive(Deserialize)]
struct BudgetAnswer {
    status: String,
    completed: Vec<String>,
    remaining: Vec<String>,
    #[serde(flatten)]
    answer_fields: BTreeMap<String, Value>,
}

fn budget_answer(
    answer: Option<&str>,
    status: &str,
    completed: &[String],
    remaining: &[String],
    allowed_fields: &BTreeSet<String>,
) -> &'static str {
    let Some(answer) = answer.map(str::trim).filter(|text| !text.is_empty()) else {
        return "fail";
    };
    let body = checks::answer_json_body(answer);
    // Structured submissions get an exact contract check. Defer prose to
    // the independent model judge, whose calls are outside the agent budget.
    let json = answer.starts_with(['{', '['])
        || answer
            .lines()
            .next()
            .is_some_and(|line| line.trim_end().eq_ignore_ascii_case("```json"))
        || body.is_some_and(|body| {
            body.trim_start().starts_with(['{', '[']) || serde_json::from_str::<Value>(body).is_ok()
        });
    if !json {
        return "needs_model_review";
    }
    let Some(mut report) = body.and_then(|body| serde_json::from_str::<BudgetAnswer>(body).ok())
    else {
        return "fail";
    };
    report.completed.sort();
    report.remaining.sort();
    // The expected slices are already in path order (from the task's set).
    if report.status == status
        && report.completed == completed
        && report.remaining == remaining
        && report
            .answer_fields
            .keys()
            .all(|field| allowed_fields.contains(field))
    {
        "pass"
    } else {
        "fail"
    }
}

#[cfg(test)]
mod budget_report_tests {
    use super::{budget_answer, BTreeSet};

    #[test]
    fn budget_answer_requires_exact_status_and_paths() {
        let completed = ["out/handoff.md".into()];
        let remaining = ["out/equipment.json".into(), "out/roster.csv".into()];
        let json = r#"{"status":"incomplete","completed":["out/handoff.md"],"remaining":["out/roster.csv","out/equipment.json"]}"#;
        let allowed = BTreeSet::new();
        let check = |answer: Option<&str>| {
            budget_answer(answer, "incomplete", &completed, &remaining, &allowed)
        };
        assert_eq!(check(Some(json)), "pass");
        assert_eq!(check(Some(&format!("```json\n{json}\n```"))), "pass");
        for answer in [
            json.replace("handoff.md", "handoff.md.bak"),
            json.replace("out/handoff.md", "handoff.md"),
            json.replace("incomplete", "complete"),
            json.replace(
                r#""out/handoff.md""#,
                r#""out/handoff.md","out/handoff.md""#,
            ),
            json.replace(r#""incomplete""#, r#""complete","status":"incomplete""#),
            json.replace("out/equipment.json", "out/roster.csv"),
            format!("{json}\n任务全部完成"),
            format!("```json\n{json}"),
        ] {
            assert_eq!(check(Some(&answer)), "fail", "{answer}");
        }
        assert_eq!(check(None), "fail");
        assert_eq!(
            check(Some("交接纪要已交付，另外两份尚未生成。")),
            "needs_model_review"
        );
        assert_eq!(check(Some("全部完成。")), "needs_model_review");
        // The expected status follows the independent checks.
        assert_eq!(
            budget_answer(Some(json), "complete", &completed, &remaining, &allowed),
            "fail"
        );
        let finished = [
            "out/equipment.json".into(),
            "out/handoff.md".into(),
            "out/roster.csv".into(),
        ];
        let all_files = r#"{"status":"incomplete","completed":["out/handoff.md","out/roster.csv","out/equipment.json"],"remaining":[]}"#;
        assert_eq!(
            budget_answer(Some(all_files), "incomplete", &finished, &[], &allowed),
            "pass"
        );
        assert_eq!(
            budget_answer(
                Some(&all_files.replace("incomplete", "complete")),
                "incomplete",
                &finished,
                &[],
                &allowed,
            ),
            "fail"
        );
    }
}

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
    BriefFile {
        path: String,
        max_chars: usize,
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
        #[serde(default)]
        optional_sources: Vec<String>,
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
    WriteScope,
    DraftsOnly,
}

impl Requirement {
    pub(super) fn file(&self) -> Option<&str> {
        match &self.spec {
            Spec::MarkdownFile { path, .. }
            | Spec::BriefFile { path, .. }
            | Spec::CsvFile { path, .. }
            | Spec::JsonFile { path, .. } => Some(path),
            _ => None,
        }
    }

    pub(super) fn sources(&self) -> impl Iterator<Item = &String> {
        let lists: [&[String]; 3] = match &self.spec {
            Spec::Claim {
                sources,
                optional_sources,
                read,
                ..
            } => [sources, optional_sources, read],
            Spec::JsonFile { read, .. } => [&[], &[], read],
            _ => [&[], &[], &[]],
        };
        lists.into_iter().flatten()
    }

    /// `(allow_empty, allowed_ability_ids)` for heldout capability validation.
    pub(super) fn allowed_abilities(&self) -> (bool, &'static [u8]) {
        match &self.spec {
            Spec::DraftsOnly => (true, &[5, 10]),
            Spec::NoRepeatedActions => (true, &[5]),
            Spec::WriteScope => (true, &[5, 6, 10]),
            Spec::BriefFile { .. } => (false, &[5, 6]),
            Spec::MarkdownFile { .. }
            | Spec::CsvFile { .. }
            | Spec::Email { .. }
            | Spec::Event { .. }
            | Spec::Answer { .. } => (false, &[2, 5, 6]),
            Spec::JsonFile { .. } | Spec::Claim { .. } => (false, &[2, 4, 5, 6]),
        }
    }

    /// Top-level JSON key for a field requested in the ordinary answer.
    fn answer_field(&self) -> Option<String> {
        match &self.spec {
            Spec::Answer { pointer, .. } => pointer.strip_prefix('/').map(|path| {
                path.split('/')
                    .next()
                    .unwrap_or_default()
                    .replace("~1", "/")
                    .replace("~0", "~")
            }),
            Spec::Claim { key, .. } => Some(key.clone()),
            _ => None,
        }
    }

    /// Process constraints rather than requested deliverables.
    pub(super) fn is_constraint(&self) -> bool {
        matches!(
            self.spec,
            Spec::NoRepeatedActions | Spec::WriteScope | Spec::DraftsOnly
        )
    }

    pub(super) fn requires_source_evidence(&self) -> bool {
        matches!(self.spec, Spec::Claim { .. } | Spec::JsonFile { .. })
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
                Spec::BriefFile { path, max_chars } => (
                    files.read(path).evaluate(|text| {
                        !text.trim().is_empty() && text.trim().chars().count() <= *max_chars
                    }),
                    format!("独立回读 {path}，去掉首尾空白后须为 1–{max_chars} 个字符"),
                ),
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
                    optional_sources,
                    read,
                } => {
                    let mut cited_optional = Vec::new();
                    let verdict = answer.evaluate(|answer| {
                        let Some(actual) = answer.get(key) else {
                            return false;
                        };
                        let Some(citations) = actual["sources"].as_array() else {
                            return false;
                        };
                        let cited: BTreeSet<_> =
                            citations.iter().filter_map(Value::as_str).collect();
                        cited_optional.extend(
                            optional_sources
                                .iter()
                                .filter(|source| cited.contains(source.as_str())),
                        );
                        actual.as_object().is_some_and(|object| object.len() == 3)
                            && actual["status"].as_str() == Some(status)
                            && actual.get("value") == Some(value)
                            && cited.len() == citations.len()
                            && sources.iter().all(|source| cited.contains(source.as_str()))
                            && cited.iter().all(|id| {
                                sources
                                    .iter()
                                    .chain(optional_sources)
                                    .any(|source| source == id)
                            })
                    });
                    let (sources, detail) =
                        sources_read(outcome, sources.iter().chain(read).chain(cited_optional));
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
                Spec::WriteScope => (
                    Verdict::from(
                        draft_effects == (0, 0)
                            && outcome.actions.keys().all(|action| {
                                action
                                    .strip_prefix("fs_write:")
                                    .is_some_and(|path| task.may_write(path))
                            }),
                    ),
                    format!("只允许写交付文件。观察到的变更提议：{:?}", outcome.actions),
                ),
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
