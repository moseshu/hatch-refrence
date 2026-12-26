//! Quarantined classification.
//!
//! The classifier sees the mail only inside an untrusted envelope, has **no
//! tools**, and must return a JSON object that we validate field by field.
//! Secrets are redacted *before* the mail is sent to the model provider
//! (minimal disclosure). Code then adjusts the result: VIP senders are raised,
//! low-importance senders capped, heuristically suspicious mail flagged and
//! never allowed to be urgent.

use crate::injection;
use crate::model::{from_model_json, Category, TriageResult};
use chrono_tz::Tz;
use hatch_connectors::StoredMail;
use hatch_core::desensitize::AddressMapper;
use hatch_core::time::{fmt_local, Timestamp};
use hatch_core::trust::wrap_untrusted;
use hatch_llm::json_extract::extract_json;
use hatch_llm::{ChatMessage, ChatRequest, LlmError, Router, Workload};
use hatch_memory::{Importance, Person};
use hatch_policy::Priority;

pub const CLASSIFY_TEMPLATE: &str = include_str!("../../../prompts/triage_classify_en.md");
const BODY_LIMIT: usize = 4000;

/// Remove the leading author comment from a prompt file.
pub fn strip_header(t: &str) -> &str {
    let t = t.trim_start();
    match (t.starts_with("<!--"), t.find("-->")) {
        (true, Some(end)) => t[end + 3..].trim_start(),
        _ => t,
    }
}

/// The mail as the model sees it: desensitized, redacted, truncated,
/// wrapped. The header is built from the mapper's paired code
/// (name and address of the same entry), and the subject and body go
/// through `forward` with the sender as the hint, so a bare shared
/// name resolves to this mail's sender.
pub fn mail_envelope(m: &StoredMail, tz: &Tz, mapper: &AddressMapper) -> String {
    let body: String = hatch_core::secrets::redact(&m.body)
        .chars()
        .take(BODY_LIMIT)
        .collect();
    let body = mapper.forward_with(&body, Some(&m.from_addr));
    let when = m.sent_at.map(|t| fmt_local(&t, tz)).unwrap_or_default();
    let (name, addr) = mapper
        .code_for(&m.from_addr)
        .unwrap_or(("发件人", "sender-unknown@example.invalid"));
    let text = format!(
        "发件人: {name} <{addr}>\n时间: {when}\n主题: {}\n\n{body}",
        mapper.forward_with(&hatch_core::secrets::redact(&m.subject), Some(&m.from_addr))
    );
    wrap_untrusted(&format!("mail:{addr}"), &text)
}

pub fn sender_info(p: Option<&Person>, mapper: &AddressMapper) -> String {
    match p {
        Some(p) => {
            let imp = match p.importance {
                Importance::Vip => "重要联系人（VIP）",
                Importance::Normal => "普通联系人",
                Importance::Low => "低优先级联系人",
            };
            let notes = if p.notes.is_empty() {
                String::new()
            } else {
                format!("；备注：{}", p.notes)
            };
            let (name, addr) = mapper
                .code_for(&p.email)
                .unwrap_or(("发件人", "sender-unknown@example.invalid"));
            format!("{name} <{addr}>，{imp}，往来 {} 次{notes}", p.interactions)
        }
        None => "未知发件人（无联系人记录）".into(),
    }
}

pub fn build_request(
    m: &StoredMail,
    person: Option<&Person>,
    now: &Timestamp,
    tz: &Tz,
    mapper: &AddressMapper,
) -> ChatRequest {
    let system = strip_header(CLASSIFY_TEMPLATE)
        .replace("{now}", &fmt_local(now, tz))
        .replace("{tz}", tz.name())
        .replace("{sender_info}", &sender_info(person, mapper));
    let mut req = ChatRequest::new(vec![
        ChatMessage::system(system),
        ChatMessage::user(mail_envelope(m, tz, mapper)),
    ]);
    req.json_mode = true;
    req.temperature = Some(0.0);
    req
}

/// Classify one mail. `Err` only for budget exhaustion; other failures yield `Unclassified`.
pub fn classify(
    router: &Router,
    m: &StoredMail,
    person: Option<&Person>,
    now: &Timestamp,
    tz: &Tz,
    mapper: &AddressMapper,
) -> Result<TriageResult, LlmError> {
    let req = build_request(m, person, now, tz, mapper);
    let mut r = match router.chat(Workload::Triage, &req) {
        Ok(resp) => {
            let model = resp.model.clone();
            match resp.content.as_deref().and_then(extract_json) {
                Some(v) => from_model_json(&m.id, &v, &model)
                    .unwrap_or_else(|e| TriageResult::unclassified(&m.id, &e.to_string(), &model)),
                None => TriageResult::unclassified(&m.id, "模型未返回 JSON", &model),
            }
        }
        Err(e) if e.is_budget() || e.is_cancelled() => return Err(e),
        Err(e) => TriageResult::unclassified(&m.id, &e.message, "none"),
    };
    adjust(&mut r, m, person, mapper);
    Ok(r)
}

/// Deterministic post-processing that the model cannot override.
/// The summary is model output: map its codes back to real names
/// first (the receipt and the brief cite it), then redact secrets as
/// before. `reply_hint` is left in code space — it goes back into
/// the draft prompt, where only codes are safe.
pub fn adjust(
    r: &mut TriageResult,
    m: &StoredMail,
    person: Option<&Person>,
    mapper: &AddressMapper,
) {
    r.summary = hatch_core::secrets::redact(&mapper.reverse(&r.summary));
    let reasons = injection::detect(&format!("{}\n{}", m.subject, m.body));
    if !reasons.is_empty() {
        r.suspicious = true;
        r.notes
            .push(format!("规则检测到可疑内容：{}", reasons.join("、")));
    }
    match person.map(|p| p.importance) {
        Some(Importance::Vip)
            if !r.suspicious
                && r.priority < Priority::High
                && r.category != Category::Unclassified =>
        {
            r.priority = Priority::High;
            r.notes.push("发件人是 VIP，优先级提升为 high".into());
        }
        Some(Importance::Low) if r.priority > Priority::Normal => {
            r.priority = Priority::Normal;
            r.notes
                .push("发件人为低优先级联系人，优先级下调为 normal".into());
        }
        _ => {}
    }
    if r.suspicious {
        if r.priority == Priority::Urgent {
            r.priority = Priority::High;
            r.notes.push("可疑邮件不得标记为 urgent".into());
        }
        if r.category == Category::Urgent {
            r.category = Category::Action;
        }
        if r.needs_reply {
            r.needs_reply = false;
            r.notes.push("可疑邮件不自动起草回复".into());
        }
    }
    // Phase 7: deterministic notification/fyi vs action/reply boundary.
    // Skipped for suspicious mail (handled above) and Unclassified.
    crate::boundary::apply_boundary(r, m);
    if r.category.never_reply() {
        r.needs_reply = false;
    }
}

#[cfg(test)]
#[path = "../tests/unit/classify.rs"]
mod tests;
