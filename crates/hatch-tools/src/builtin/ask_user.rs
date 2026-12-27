//! `ask_user`: a structured question to the user, with 2–4 options.
//!
//! There is no pre-existing "block the turn until the user answers"
//! mechanism in hatch — approvals are deliberately asynchronous
//! events. This tool reuses the closest existing machinery instead of
//! inventing a parallel one: the question is a row in the same
//! persisted [`ApprovalQueue`] (kind `ask_user`, TTL = the timeout),
//! and the tool call polls it until the user answers through the
//! dedicated answer entry points (`POST /v1/questions/{id}/answer`,
//! `hatch questions answer`), the question is rejected, or the TTL
//! expires. The answer travels in the approval's `note` as JSON, so
//! the generic approve path also works: an `ask_user` executor is
//! registered whose only job is to echo the note back as its receipt,
//! which keeps the queue's executed-state bookkeeping harmless.
//!
//! Once the waiting call has read an approved answer it settles the
//! row to Executed itself (receipt = the answer note). An answered
//! question has no separate side effect left to execute, so leaving
//! the row in Approved would be wrong twice over: it would show as
//! still awaiting execution in the approval list, and the turn-end
//! verification counts Approved rows as pending and would replace the
//! turn's answer with a "still waiting" message.
//!
//! The tool is a generic interaction primitive: it carries a question
//! and options, nothing about any domain. While the call blocks, the
//! turn is suspended; the cancel token (Ctrl-C / turn cancel) always
//! wins, and the timeout guarantees the call never hangs forever.

use crate::tool::{arg_opt_str, arg_str, PlannedAction, Tool, ToolContext, ToolOutput};
use chrono::Duration;
use hatch_core::time::{now as now_ts, Timestamp};
use hatch_core::{ids, Error, Result};
use hatch_llm::ToolSpec;
use hatch_policy::{ActionClass, ApprovalQueue, ApprovalStatus, NewApproval, SubmitOutcome};
use hatch_store::Db;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Instant;

/// Approval kind used for questions.
pub const ASK_KIND: &str = "ask_user";

const DEFAULT_TIMEOUT_SECS: u64 = 300;
const MAX_TIMEOUT_SECS: u64 = 1800;
const POLL_MS: u64 = 200;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AskOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// Payload stored on the `ask_user` approval: exactly what the user
/// was asked, so answer entry points can validate a choice against it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AskUserPayload {
    pub question: String,
    pub options: Vec<AskOption>,
    #[serde(default = "default_true")]
    pub allow_other: bool,
}

fn default_true() -> bool {
    true
}

impl AskUserPayload {
    pub fn preview(&self) -> String {
        let mut s = format!("问题: {}", self.question);
        for (i, o) in self.options.iter().enumerate() {
            s.push_str(&format!("\n{}. {}", i + 1, o.label));
            if !o.description.is_empty() {
                s.push_str(&format!(" — {}", o.description));
            }
        }
        if self.allow_other {
            s.push_str("\n也可以自由输入其他回答。");
        }
        s
    }
}

fn parse_args(args: &Value) -> Result<(AskUserPayload, u64)> {
    let question = arg_str(args, "question")?.trim().to_string();
    if question.is_empty() {
        return Err(Error::Invalid("`question` must not be empty".into()));
    }
    let raw = args
        .get("options")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Invalid("`options` must be an array of 2-4 options".into()))?;
    if !(2..=4).contains(&raw.len()) {
        return Err(Error::Invalid(format!(
            "`options` must have 2-4 entries, got {}",
            raw.len()
        )));
    }
    let mut options = Vec::new();
    for o in raw {
        let opt = match o {
            Value::String(label) => AskOption {
                label: label.trim().to_string(),
                description: String::new(),
            },
            Value::Object(_) => AskOption {
                label: arg_str(o, "label")?.trim().to_string(),
                description: arg_opt_str(o, "description")
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            },
            _ => {
                return Err(Error::Invalid(
                    "each option must be a string or {label, description}".into(),
                ))
            }
        };
        if opt.label.is_empty() {
            return Err(Error::Invalid("option labels must not be empty".into()));
        }
        if options.iter().any(|p: &AskOption| p.label == opt.label) {
            return Err(Error::Invalid(format!(
                "duplicate option label '{}'",
                opt.label
            )));
        }
        options.push(opt);
    }
    let allow_other = args
        .get("allow_other")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let timeout = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(1, MAX_TIMEOUT_SECS);
    Ok((
        AskUserPayload {
            question,
            options,
            allow_other,
        },
        timeout,
    ))
}

/// How the user picked an option: by position or by exact label.
pub enum Choice {
    Index(usize),
    Label(String),
}

fn answered_already(id: &str, status: ApprovalStatus) -> Error {
    Error::Conflict(format!("question {id} is already {}", status.as_str()))
}

/// Record the user's answer to a pending `ask_user` question. Shared
/// by the HTTP and CLI answer entry points. Returns the answer JSON
/// (`{choice, label, text}`) that the waiting tool call will read.
pub fn answer_question(
    db: &Db,
    id: &str,
    choice: Option<Choice>,
    text: Option<String>,
    now: &Timestamp,
) -> Result<Value> {
    let q = ApprovalQueue::new(db);
    let a = q.get(id)?;
    if a.kind != ASK_KIND {
        return Err(Error::Invalid(format!(
            "{id} is not a question (kind {})",
            a.kind
        )));
    }
    if a.status != ApprovalStatus::Pending {
        return Err(answered_already(id, a.status));
    }
    let payload: AskUserPayload = serde_json::from_value(a.payload.clone())
        .map_err(|e| Error::Invalid(format!("bad ask_user payload: {e}")))?;
    let text = text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    let (idx, label) = match choice {
        Some(Choice::Index(i)) => {
            let o = payload.options.get(i).ok_or_else(|| {
                Error::Invalid(format!(
                    "choice {} out of range ({} options)",
                    i + 1,
                    payload.options.len()
                ))
            })?;
            (Some(i), o.label.clone())
        }
        Some(Choice::Label(l)) => {
            let (i, o) = payload
                .options
                .iter()
                .enumerate()
                .find(|(_, o)| o.label == l)
                .ok_or_else(|| Error::Invalid(format!("no option labelled '{l}'")))?;
            (Some(i), o.label.clone())
        }
        None => (None, "其他".to_string()),
    };
    if idx.is_none() && text.is_none() {
        return Err(Error::Invalid("answer needs a choice or free text".into()));
    }
    if text.is_some() && idx.is_none() && !payload.allow_other {
        return Err(Error::Invalid(
            "this question does not allow free-text answers".into(),
        ));
    }
    let answer = json!({"choice": idx, "label": label, "text": text});
    let status = match q.decide(id, true, &answer.to_string(), now) {
        Ok(status) => status,
        // Someone else answered between the check above and here.
        Err(e) => match q.get(id)?.status {
            ApprovalStatus::Pending => return Err(e),
            decided => return Err(answered_already(id, decided)),
        },
    };
    if status != ApprovalStatus::Approved {
        return Err(Error::Conflict(format!(
            "question {id} is {} (expired questions cannot be answered)",
            status.as_str()
        )));
    }
    Ok(answer)
}

/// Format one recorded answer as the clarification text: the chosen
/// label, plus free text when the user added any.
fn clarification_answer(note: &Value) -> Option<String> {
    if note.is_object() {
        let label = note.get("label").and_then(Value::as_str).unwrap_or("").trim();
        let text = note.get("text").and_then(Value::as_str).unwrap_or("").trim();
        match (label.is_empty(), text.is_empty()) {
            (true, true) => None,
            (false, true) => Some(label.to_string()),
            (true, false) => Some(text.to_string()),
            (false, false) => Some(format!("{label}（{text}）")),
        }
    } else if let Some(text) = note.as_str() {
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    } else {
        None
    }
}

/// Answers the user gave to `ask_user` questions of one turn, as
/// trusted intent clarifications. Both answer entry points (`POST
/// /v1/questions/{id}/answer` and `hatch questions answer`) record
/// through [`answer_question`], which decides the approval row this
/// reads: the question id and text come from the stored payload, the
/// answer from its note. The binding is the turn that asked: the
/// row's `turn_id` (written when the question was submitted) must
/// equal this turn's id. Origin and `decided_at >= since` stay as
/// auxiliary constraints, but they are not the binding — two turns
/// of one session share an origin, and whole-second timestamps let
/// a previous turn's answer fall into a new turn that starts in the
/// same second. A row recorded without a turn id (empty) never
/// matches a real turn, so a legacy unbound answer is unusable
/// rather than borrowed.
pub fn answered_clarifications(
    db: &Db,
    origin: &str,
    turn_id: &str,
    since: &Timestamp,
) -> Result<Vec<crate::intent::IntentClarification>> {
    let mut found: Vec<(Timestamp, crate::intent::IntentClarification)> = Vec::new();
    // Stored timestamps keep only whole seconds, so compare in
    // whole seconds: an answer given in the same second the turn
    // started still counts (its question was asked in this turn).
    let since_secs = since.timestamp();
    for a in ApprovalQueue::new(db).list(Some(ApprovalStatus::Executed))? {
        if a.kind != ASK_KIND || a.origin != origin || a.turn_id != turn_id {
            continue;
        }
        let Some(decided) = a.decided_at.filter(|d| d.timestamp() >= since_secs) else {
            continue;
        };
        let Ok(payload) = serde_json::from_value::<AskUserPayload>(a.payload.clone()) else {
            continue;
        };
        let Some(answer) = serde_json::from_str::<Value>(&a.note)
            .ok()
            .and_then(|n| clarification_answer(&n))
            .or_else(|| clarification_answer(&Value::String(a.note.clone())))
        else {
            continue;
        };
        found.push((
            decided,
            crate::intent::IntentClarification {
                question_id: a.id,
                question: payload.question,
                answer,
            },
        ));
    }
    found.sort_by_key(|(d, _)| *d);
    Ok(found.into_iter().map(|(_, c)| c).collect())
}

/// Turn a decided approval's note into the tool result the model sees.
fn result_from_note(note: &str) -> Value {
    let note = note.trim();
    if note.is_empty() {
        return json!({"answered": true, "choice": null, "label": null, "text": null,
                      "note": "用户已确认，但未给出具体选项"});
    }
    match serde_json::from_str::<Value>(note) {
        Ok(v) if v.is_object() => {
            let mut out = json!({"answered": true});
            if let (Value::Object(dst), Value::Object(src)) = (&mut out, &v) {
                for k in ["choice", "label", "text"] {
                    dst.insert(k.into(), src.get(k).cloned().unwrap_or(Value::Null));
                }
            }
            out
        }
        // Generic approve with a free-form note: treat it as the answer text.
        _ => json!({"answered": true, "choice": null, "label": null, "text": note}),
    }
}

pub struct AskUser;

/// Idempotency key for a question. The turn that asks it is part
/// of the key: the same question asked again in a later turn —
/// same origin, same model call id (Gemini reuses `gemini_call_0`
/// across steps and turns) — creates an independent row instead of
/// returning the old decided row with its old answer. The question
/// payload is part of the key too: the same question text with
/// different options (or a different `allow_other`) is a different
/// question — within one turn a provider that synthesises call ids
/// can reuse the same id across steps, so the text alone cannot
/// tell a re-ask with new options from a resubmission. The payload
/// serializes canonically (struct field order, options in order),
/// so option order is significant. Within one turn the key is
/// unchanged for identical arguments, so a resumed dispatch still
/// finds the same row: the resume path rebuilds the original turn
/// id from the recorded unit.
fn question_key(origin: &str, call_id: &str, turn_id: &str, payload: &AskUserPayload) -> String {
    // serde_json writes struct fields in declaration order, so the
    // same question always serializes the same way; to_string cannot
    // fail for this payload, and the fallback keeps the question
    // text in the key rather than dropping the payload entirely.
    let canonical =
        serde_json::to_string(payload).unwrap_or_else(|_| payload.question.clone());
    ids::stable_id("ask", &[origin, call_id, turn_id, &canonical])
}

impl Tool for AskUser {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_user".into(),
            description: "Ask the user a structured question with 2-4 options and WAIT for their choice — this call blocks the turn until the user answers (or the timeout expires). Use it when a decision genuinely belongs to the user and you cannot continue without it (which of several approaches, confirm a preference); do not use it for things you can decide or look up yourself. Do NOT use show_options for this: show_options only displays options as a card and does not wait for an answer. Free-text answers are allowed by default. Set `allow_other: false` only when the listed options cover every valid answer. Leave free text enabled when the options are suggestions or the user may need to supply a different date, recipient, or constraint. The result is JSON: {answered, choice, label, text}. answered=false means the user declined or did not answer in time — proceed with your best judgement and say so.".into(),
            parameters: json!({"type": "object", "properties": {
                "question": {"type": "string", "description": "the question, in the user's language"},
                "options": {"type": "array", "minItems": 2, "maxItems": 4, "items": {"type": "object", "properties": {
                    "label": {"type": "string"},
                    "description": {"type": "string"}
                }, "required": ["label"]}, "description": "2-4 options (plain strings also accepted)"},
                "allow_other": {"type": "boolean", "description": "allow a free-text answer instead of an option (default true)"},
                "timeout_secs": {"type": "integer", "description": "how long to wait for an answer (default 300, max 1800)"}
            }, "required": ["question", "options"]}),
        }
    }

    fn class(&self) -> ActionClass {
        ActionClass::ReadPersonal
    }

    fn plan(&self, args: &Value, _ctx: &ToolContext) -> Result<PlannedAction> {
        let (p, _) = parse_args(args)?;
        Ok(PlannedAction {
            summary: format!("向用户提问：{}", p.question),
            ..Default::default()
        })
    }

    fn call(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let (payload, timeout_secs) = parse_args(args)?;
        let q = ApprovalQueue::new(ctx.db);
        let key = question_key(&ctx.origin, &ctx.call_id, &ctx.turn_id, &payload);
        let existing = match q.by_key(&key)? {
            Some(existing) => Some(existing),
            None if !ctx.turn_id.is_empty() => {
                // Before v28 the key omitted the options. Only reuse an
                // old record if it asked exactly the same question.
                let legacy_key = ids::stable_id(
                    "ask",
                    &[&ctx.origin, &ctx.call_id, &payload.question, &ctx.turn_id],
                );
                q.by_key(&legacy_key)?.filter(|old| {
                    old.kind == ASK_KIND
                        && old.origin == ctx.origin
                        && old.turn_id == ctx.turn_id
                        && serde_json::from_value::<AskUserPayload>(old.payload.clone())
                            .is_ok_and(|saved| saved == payload)
                })
            }
            None => None,
        };
        let id = if let Some(existing) = existing {
            existing.id
        } else {
            match q.submit(
                &NewApproval {
                    turn_id: ctx.turn_id.clone(),
                    idempotency_key: key,
                    kind: ASK_KIND.into(),
                    class: ActionClass::ReadPersonal,
                    title: format!("问题：{}", payload.question),
                    preview: payload.preview(),
                    payload: serde_json::to_value(&payload)?,
                    reasons: vec![],
                    origin: ctx.origin.clone(),
                    ttl: Duration::seconds(timeout_secs as i64),
                },
                &ctx.now,
            )? {
                SubmitOutcome::Created(id) | SubmitOutcome::Existing(id, _) => id,
            }
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(timeout_secs);
        loop {
            let a = q.get(&id)?;
            match a.status {
                ApprovalStatus::Approved => {
                    // The answer is in hand; settle the row so it is
                    // not mistaken for work still awaiting execution.
                    // Best-effort: a settle failure must not lose an
                    // answer the user already gave.
                    let note = a.note.clone();
                    let _ = q.mark_executed(&id, &note, &ctx.now);
                    return Ok(ToolOutput::system(result_from_note(&note).to_string()));
                }
                ApprovalStatus::Executed => {
                    return Ok(ToolOutput::system(result_from_note(&a.note).to_string()));
                }
                ApprovalStatus::Rejected => {
                    return Ok(ToolOutput::system(
                        json!({"answered": false, "reason": "user_declined"}).to_string(),
                    ));
                }
                ApprovalStatus::Expired | ApprovalStatus::Invalidated => {
                    return Ok(ToolOutput::system(
                        json!({"answered": false, "reason": "timeout", "timeout_secs": timeout_secs})
                            .to_string(),
                    ));
                }
                ApprovalStatus::Failed | ApprovalStatus::NeedsReview => {
                    return Ok(ToolOutput::system(
                        json!({"answered": false, "reason": "question_failed"}).to_string(),
                    ));
                }
                ApprovalStatus::Pending => {}
            }
            if Instant::now() >= deadline {
                // Mirror approval expiry: flip it so no late answer can
                // be recorded against a question nobody is waiting on.
                let _ = q.expire_due(&now_ts());
                return Ok(ToolOutput::system(
                    json!({"answered": false, "reason": "timeout", "timeout_secs": timeout_secs})
                        .to_string(),
                ));
            }
            if ctx.cancel.sleep(std::time::Duration::from_millis(POLL_MS)) {
                return Err(Error::Cancelled(
                    ctx.cancel.reason().unwrap_or_else(|| "cancelled".into()),
                ));
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/builtin/ask_user.rs"]
mod tests;
