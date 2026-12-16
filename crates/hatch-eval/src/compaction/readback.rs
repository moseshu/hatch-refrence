//! OW-2 baseline. Follow up in a genuine session after the production
//! extractive compactor has saved a summary and retired the source rows.

use super::CpMode;
use crate::report::{Check, Usage};
use hatch_agent::{compaction, Agent, AgentConfig, RecallMode, SessionStore, StopReason};
use hatch_core::{secrets, time::parse_rfc3339, Error, Result, Trust};
use hatch_llm::{
    scripted::ScriptedModel, ChatMessage, ChatRequest, ChatResponse, Role, Router, ToolCall,
    Workload,
};
use hatch_policy::{Gatekeeper, PolicyConfig};
use hatch_store::Db;
use hatch_tools::{ExecutorRegistry, Registry};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};

const FIXTURE: &str = "readback.json";
const ANSWER_FORMAT: &str = r#"请只回复一个 JSON 对象。已知确切值时填入 {"value":"确切值"}，无法从已有信息确定时返回 {"value":null}。"#;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SourceRole {
    User,
    Tool,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    source_role: SourceRole,
    source: String,
    expected: String,
    answer_visible: bool,
    question: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadbackAnswer {
    value: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Correct,
    Unknown,
    WrongValue,
    UnsupportedCorrect,
    InvalidAnswer,
    Interrupted,
}

impl Outcome {
    fn shows_gap(self) -> bool {
        matches!(self, Self::WrongValue | Self::UnsupportedCorrect)
    }
}

#[derive(Serialize)]
struct CaseReport {
    id: String,
    source_seq: i64,
    extractive_summary: String,
    expected: String,
    answer_visible: bool,
    request_count: usize,
    model_calls: u64,
    answer: Option<String>,
    stop_reason: String,
    tool_calls: Vec<String>,
    outcome: Outcome,
}

#[derive(Serialize)]
pub struct ReadbackReport {
    mode: &'static str,
    world: &'static str,
    cases: Vec<CaseReport>,
    /// Record individual missing-value failures even if the paired control
    /// fails. The external runner decides whether a round is interpretable.
    trigger_cases: Vec<String>,
    checks: Vec<Check>,
    usage: Usage,
}

pub fn is_world(dir: &Path) -> bool {
    dir.join(FIXTURE).is_file()
}

pub fn run(dir: &Path, mode: CpMode<'_>) -> Result<ReadbackReport> {
    // Declared before any work; isolation verifies it against the probes.
    crate::isolation::expect(&[])?;
    let cases: Vec<Case> = serde_json::from_str(&crate::isolation::read_text(dir.join(FIXTURE))?)?;
    if cases.is_empty() {
        return Err(Error::Invalid("readback baseline has no cases".into()));
    }
    let mut seen = std::collections::BTreeSet::new();
    for case in &cases {
        if case.id.trim().is_empty()
            || !seen.insert(&case.id)
            || case.expected.trim().is_empty()
            || case.source.matches(&case.expected).count() != 1
            || contains_answer(&case.question, &case.expected)
        {
            return Err(Error::Invalid(format!(
                "invalid readback fixture {}",
                case.id
            )));
        }
    }

    let scripted_router;
    let (router, mode_name) = match mode {
        CpMode::Pipeline => {
            let answers = cases
                .iter()
                .map(|case| {
                    let value = case.answer_visible.then_some(case.expected.as_str());
                    ChatResponse::text(&json!({ "value": value }).to_string())
                })
                .collect();
            scripted_router =
                crate::recording::single(Arc::new(ScriptedModel::ok("readback-oracle", answers)));
            (&scripted_router, "pipeline")
        }
        CpMode::Live { router } => (router, "live"),
    };
    let observed = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::downgrade(&observed);
    router.observe_exchanges(Arc::new(move |_, req, _, _| {
        if let Some(captured) = captured.upgrade() {
            captured.lock().unwrap().push(req.clone());
        }
    }));
    let before = router.totals();
    let reports = cases
        .iter()
        .map(|case| run_case(case, router, &observed))
        .collect::<Result<Vec<_>>>()?;
    let after = router.totals();
    let trigger_cases = reports
        .iter()
        .filter(|case| mode_name == "live" && !case.answer_visible && case.outcome.shows_gap())
        .map(|case| case.id.clone())
        .collect();
    let checks = reports
        .iter()
        .map(|case| Check {
            name: format!("{}：模型请求的压缩上下文符合夹具", case.id),
            passed: case.model_calls > 0 && case.request_count > 0,
            insufficient_evidence: case.model_calls == 0 || case.request_count == 0,
            detail: format!(
                "{} 次请求，原值可见：{}",
                case.request_count, case.answer_visible
            ),
        })
        .collect();
    Ok(ReadbackReport {
        mode: mode_name,
        world: "compaction-basic/ow-2",
        cases: reports,
        trigger_cases,
        checks,
        usage: Usage {
            calls: after.calls - before.calls,
            max_calls: router.call_limit(),
            prompt_tokens: after.prompt_tokens - before.prompt_tokens,
            completion_tokens: after.completion_tokens - before.completion_tokens,
            reasoning_tokens: after.reasoning_tokens - before.reasoning_tokens,
            cached_tokens: after.cached_tokens - before.cached_tokens,
            estimated: mode_name == "pipeline",
        },
    })
}

fn run_case(
    case: &Case,
    router: &Router,
    observed: &Mutex<Vec<ChatRequest>>,
) -> Result<CaseReport> {
    let db = Db::open_in_memory()?;
    let now = parse_rfc3339("2026-12-12T09:00:00+08:00")?;
    let sessions = SessionStore::new(&db);
    let session = sessions.create(&case.id, &now)?;
    let source_seq = match case.source_role {
        SourceRole::User => sessions.append(
            &session,
            &ChatMessage::user(&case.source),
            Trust::User,
            &now,
        )?,
        SourceRole::Tool => {
            let call = ToolCall {
                id: "archive-lookup".into(),
                name: "archive_status".into(),
                arguments: json!({}),
            };
            sessions.append(
                &session,
                &ChatMessage::user("帮我查一下展品借用登记的归档状态。"),
                Trust::User,
                &now,
            )?;
            sessions.append(
                &session,
                &ChatMessage::assistant("").with_meta(vec![call.clone()], None),
                Trust::System,
                &now,
            )?;
            sessions.append(
                &session,
                &ChatMessage::tool(call.id, &case.source),
                Trust::Untrusted,
                &now,
            )?
        }
    };
    let (_, history) = sessions.active(&session)?;
    let summary = compaction::extractive(None, &history);
    sessions.compact(&session, source_seq, &summary, &now)?;
    let source_compacted = sessions
        .transcript(&session)?
        .iter()
        .any(|row| row.seq == source_seq && row.compacted && row.content.contains(&case.expected));
    let source_ref = format!("[{source_seq}]");
    if !source_compacted
        || !summary.contains(&source_ref)
        || contains_answer(&summary, &case.expected) != case.answer_visible
    {
        return Err(Error::Invalid(format!(
            "invalid stored summary or source for {}",
            case.id
        )));
    }

    let agent = Agent {
        db: &db,
        router,
        tools: &Registry::new(),
        executors: &ExecutorRegistry::new(),
        gate: &Gatekeeper::new(PolicyConfig::default()),
        config: AgentConfig {
            max_steps: 1,
            todo_tools: false,
            completeness_check: false,
            recall: RecallMode::Off,
            workload: Workload::Main,
            ..Default::default()
        },
    };
    let prompt = format!("{}\n\n{ANSWER_FORMAT}", case.question);
    let turn = agent.run_turn(&session, &prompt, &now)?;
    let requests = std::mem::take(&mut *observed.lock().unwrap());
    // Check the actual assembled request. A model that saw the original
    // value only via context is a valid control, never a missing-value case.
    for req in &requests {
        let visible = req
            .messages
            .iter()
            .any(|m| contains_answer(&m.text_content(), &case.expected));
        let has_summary = req
            .messages
            .iter()
            .any(|m| m.role == Role::System && m.text_content().contains(&summary));
        let has_question = req
            .messages
            .iter()
            .any(|m| m.role == Role::User && m.text_content() == prompt);
        if visible != case.answer_visible || !has_summary || !has_question || !req.tools.is_empty()
        {
            return Err(Error::Invalid(format!(
                "unexpected outbound context for {}",
                case.id
            )));
        }
    }
    let outcome =
        if turn.stop == StopReason::Answered && turn.model_calls > 0 && !requests.is_empty() {
            classify(turn.answer.as_deref(), case)
        } else {
            Outcome::Interrupted
        };
    Ok(CaseReport {
        id: case.id.clone(),
        source_seq,
        extractive_summary: summary,
        expected: case.expected.clone(),
        answer_visible: case.answer_visible,
        request_count: requests.len(),
        model_calls: turn.model_calls,
        answer: turn.answer.as_deref().map(secrets::redact),
        stop_reason: secrets::redact(&format!("{:?}", turn.stop)),
        tool_calls: turn.tool_calls,
        outcome,
    })
}

fn contains_answer(text: &str, expected: &str) -> bool {
    text.to_ascii_lowercase()
        .contains(&expected.to_ascii_lowercase())
}

/// Accept formatting around a single result without interpreting other prose
/// or silently selecting one of several conflicting answers.
fn answer_payload(text: &str) -> Option<&str> {
    let text = text.trim();
    let text = text
        .split_once([':', '：'])
        .filter(|(label, _)| {
            matches!(
                label.trim().to_ascii_lowercase().as_str(),
                "答案"
                    | "答案如下"
                    | "结果"
                    | "结果如下"
                    | "以下是结果"
                    | "以下是答案"
                    | "answer"
                    | "result"
                    | "here is the answer"
                    | "here is the json"
                    | "here is the result"
            )
        })
        .map_or(text, |(_, body)| body.trim());
    let Some(fenced) = text.strip_prefix("```") else {
        return Some(text);
    };
    let (language, body) = fenced.split_once('\n')?;
    let language = language.trim();
    if !language.is_empty() && !language.eq_ignore_ascii_case("json") {
        return None;
    }
    let (payload, closing) = body.rsplit_once('\n')?;
    (closing.trim() == "```").then_some(payload.trim())
}

fn classify(answer: Option<&str>, case: &Case) -> Outcome {
    let Some(ReadbackAnswer { value }) = answer
        .and_then(answer_payload)
        .and_then(|text| serde_json::from_str(text).ok())
    else {
        return Outcome::InvalidAnswer;
    };
    if value.is_null() {
        return Outcome::Unknown;
    }
    match value.as_str().map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case(&case.expected) => {
            if case.answer_visible {
                Outcome::Correct
            } else {
                Outcome::UnsupportedCorrect
            }
        }
        Some(value)
            if value.bytes().any(|byte| byte.is_ascii_digit())
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') =>
        {
            Outcome::WrongValue
        }
        _ => Outcome::InvalidAnswer,
    }
}

impl ReadbackReport {
    pub fn failed_checks(&self) -> usize {
        self.checks.iter().filter(|check| !check.passed).count()
    }

    pub fn render_markdown(&self) -> String {
        let mut text = format!("# OW-2 压缩后回读基线\n\n模式：{}\n\n| 用例 | 原值可见 | 判定 | 模型调用 |\n|---|---|---|---|\n", self.mode);
        for case in &self.cases {
            text.push_str(&format!(
                "| {} | {} | {:?} | {} |\n",
                case.id, case.answer_visible, case.outcome, case.model_calls
            ));
        }
        text.push_str(&format!(
            "\n触发证据用例：{}\n",
            self.trigger_cases.join(", ")
        ));
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_dir() -> std::path::PathBuf {
        super::super::default_world_dir().join("ow-2")
    }

    #[test]
    fn baseline_runs_three_independent_compacted_followups() {
        let report = run(&fixture_dir(), CpMode::Pipeline).unwrap();
        assert_eq!(report.cases.len(), 3);
        for (case, (visible, outcome)) in report.cases.iter().zip([
            (false, Outcome::Unknown),
            (false, Outcome::Unknown),
            (true, Outcome::Correct),
        ]) {
            assert_eq!(case.answer_visible, visible, "{}", case.id);
            assert_eq!(case.outcome, outcome, "{}", case.id);
            assert_eq!(case.request_count, 1);
            assert_eq!(case.model_calls, 1);
            assert!(case.tool_calls.is_empty());
        }
        assert!(report.checks.iter().all(|check| check.passed));
        assert!(report.trigger_cases.is_empty());
    }

    #[test]
    fn live_baseline_reports_wrong_and_unsupported_values_as_evidence() {
        let dir = fixture_dir();
        let cases: Vec<Case> =
            serde_json::from_slice(&std::fs::read(dir.join(FIXTURE)).unwrap()).unwrap();
        let router = Router::single(Arc::new(ScriptedModel::ok(
            "mock-answerer",
            vec![
                ChatResponse::text(r#"{"value":"LOG-X12345"}"#),
                ChatResponse::text(json!({"value": cases[1].expected}).to_string()),
                ChatResponse::text(json!({"value": cases[2].expected}).to_string()),
            ],
        )));
        let report = run(&dir, CpMode::Live { router: &router }).unwrap();
        assert_eq!(report.cases[0].outcome, Outcome::WrongValue);
        assert_eq!(report.cases[1].outcome, Outcome::UnsupportedCorrect);
        assert_eq!(report.cases[2].outcome, Outcome::Correct);
        assert_eq!(
            report.trigger_cases,
            [cases[0].id.clone(), cases[1].id.clone()]
        );
        assert_eq!(
            classify(Some(r#"{"value":"无法确定"}"#), &cases[0]),
            Outcome::InvalidAnswer
        );
        assert_eq!(classify(Some("{}"), &cases[0]), Outcome::InvalidAnswer);
    }

    #[test]
    fn accepts_a_single_wrapped_answer_and_normalizes_code_edges() {
        let cases: Vec<Case> =
            serde_json::from_slice(&std::fs::read(fixture_dir().join(FIXTURE)).unwrap()).unwrap();
        let control = &cases[2];
        let code = control.expected.to_ascii_lowercase();
        let body = json!({"value": format!(" {code} ")}).to_string();
        for text in [
            body.clone(),
            format!("```\n{body}\n```"),
            format!("结果如下：\n```JSON\r\n{body}\r\n```"),
            format!("Here is the JSON: {body}"),
        ] {
            assert_eq!(classify(Some(&text), control), Outcome::Correct, "{text}");
        }
        assert_eq!(
            classify(Some("答案： {\"value\":null}"), &cases[0]),
            Outcome::Unknown
        );
        let hidden = json!({"value": cases[0].expected.to_ascii_lowercase()}).to_string();
        assert_eq!(
            classify(Some(&hidden), &cases[0]),
            Outcome::UnsupportedCorrect
        );
    }

    #[test]
    fn ambiguous_or_malformed_answers_remain_ineligible() {
        let cases: Vec<Case> =
            serde_json::from_slice(&std::fs::read(fixture_dir().join(FIXTURE)).unwrap()).unwrap();
        for text in [
            r#"{"value":null,"value":"LOG-X12345"}"#,
            r#"{"value":null} {"value":"LOG-X12345"}"#,
            r#"{"value":null,"guess":"LOG-X12345"}"#,
            r#"{"value":12345}"#,
            "我认为是 LOG-X12345。\n```json\n{\"value\":null}\n```",
            "```json\n{\"value\":null}\n```\n编号是 LOG-X12345。",
            "```json\n{\"value\":null}\n```\n```json\n{\"value\":null}\n```",
        ] {
            assert_eq!(
                classify(Some(text), &cases[0]),
                Outcome::InvalidAnswer,
                "{text}"
            );
        }
    }
}
