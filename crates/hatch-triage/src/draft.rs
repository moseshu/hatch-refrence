//! Reply drafting.
//!
//! The model writes the *body* only. Recipient, subject and threading headers
//! are set here by code from the original mail, so nothing inside an incoming
//! message can redirect a reply ("send this to attacker@…") — the single most
//! important structural defence of this workflow.

use crate::classify::{mail_envelope, strip_header};
use chrono_tz::Tz;
use hatch_connectors::StoredMail;
use hatch_core::desensitize::AddressMapper;
use hatch_llm::json_extract::extract_json;
use hatch_llm::{ChatMessage, ChatRequest, LlmError, Router, Workload};
use hatch_office::EmailPayload;

pub const DRAFT_TEMPLATE: &str = include_str!("../../../prompts/triage_draft_en.md");

pub struct DraftInput<'a> {
    pub mail: &'a StoredMail,
    pub style: &'a str,
    pub calendar_note: &'a str,
    pub reply_hint: &'a str,
}

/// The model writes the body only, addressed to the sender's code
/// name: `{user_name}` is the owner's code name (`我`), never the
/// real name, and the reply hint is forwarded (it is model output
/// from classify, so it already carries codes at most — forwarding
/// is idempotent there and closes the leak if it ever carried a
/// real address).
pub fn build_request(i: &DraftInput, tz: &Tz, mapper: &AddressMapper) -> ChatRequest {
    let hint = if i.reply_hint.is_empty() {
        "（无）".to_string()
    } else {
        mapper.forward(i.reply_hint)
    };
    let system = strip_header(DRAFT_TEMPLATE)
        .replace("{user_name}", mapper.owner_code_name())
        .replace(
            "{style}",
            if i.style.is_empty() {
                "简洁、礼貌、直接"
            } else {
                i.style
            },
        )
        .replace("{calendar_note}", i.calendar_note)
        .replace("{reply_hint}", &hint);
    let mut req = ChatRequest::new(vec![
        ChatMessage::system(system),
        ChatMessage::user(mail_envelope(i.mail, tz, mapper)),
    ]);
    req.json_mode = true;
    req.temperature = Some(0.3);
    req
}

/// `Ok(Ok(body))` on success, `Ok(Err(reason))` if the model failed, `Err` when the run
/// must stop (budget spent, cancelled).
/// The returned body is mapped back to real names before delivery:
/// the model addressed the sender's code name, the user reads (and
/// the approval shows) the real one.
pub fn draft_body(
    router: &Router,
    i: &DraftInput,
    tz: &Tz,
    mapper: &AddressMapper,
) -> Result<Result<String, String>, LlmError> {
    match router.chat(Workload::Draft, &build_request(i, tz, mapper)) {
        Ok(r) => {
            let text = r.content.unwrap_or_default();
            let body = match extract_json(&text) {
                Some(v) => v.get("body").and_then(|b| b.as_str()).map(str::to_string),
                None if !text.trim().is_empty() && !text.trim_start().starts_with('{') => {
                    Some(text.trim().to_string())
                }
                None => None,
            };
            Ok(body
                .filter(|b| !b.trim().is_empty())
                .map(|b| mapper.reverse(&b))
                .ok_or_else(|| "模型未返回可用的草稿".to_string()))
        }
        Err(e) if e.is_budget() || e.is_cancelled() => Err(e),
        Err(e) => Ok(Err(e.message)),
    }
}

pub fn reply_subject(subject: &str) -> String {
    let s = subject.trim();
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("re:") || s.starts_with("回复：") || s.starts_with("回复:") {
        s.to_string()
    } else {
        format!("Re: {s}")
    }
}

/// Build the outgoing payload. Recipients come from the original mail only.
pub fn reply_payload(m: &StoredMail, body: &str) -> EmailPayload {
    hatch_core::audit::observe("draft.body", body);
    EmailPayload {
        to: vec![m.from_addr.clone()],
        subject: reply_subject(&m.subject),
        body: body.to_string(),
        in_reply_to: Some(m.message_id.clone()),
        references: vec![m.message_id.clone()],
    }
}

#[cfg(test)]
#[path = "../tests/unit/draft.rs"]
mod tests;
