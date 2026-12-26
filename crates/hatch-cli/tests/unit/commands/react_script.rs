//! The scripted stand-in for a ReAct turn's model (T02: moved out of
//! production). It opens the first URL in the goal and answers from
//! the fetched page; it never knows the fact in advance, so the page
//! is genuinely read through `web_fetch`.

use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, Role, Router, ToolCall};
use serde_json::json;
use std::sync::Arc;

pub(crate) fn react_script_router(goal: &str) -> Router {
    let goal = goal.to_string();
    Router::single(Arc::new(FnModel::new("react-script", move |req| {
        let url = first_url(&goal).expect("脚本目标应含网址");
        let observed: Vec<String> = req
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| unwrap_fence(&m.text_content()))
            .collect();
        if observed.is_empty() {
            return Ok(ChatResponse::calls(vec![ToolCall {
                id: "c-web".into(),
                name: "web_fetch".into(),
                arguments: json!({"url": url}),
            }]));
        }
        let excerpt: String = observed.join("\n").chars().take(2000).collect();
        Ok(ChatResponse::text(format!("来源：{url}\n要点：\n{excerpt}")))
    })))
}

/// The first http(s) URL in the text, if any — the page the turn
/// opens. The scripted model reads the goal the same way a real
/// model would: it finds the URL the user named. Goals are Chinese
/// text with no spaces, so the URL is scanned out of the middle of
/// a run of characters: it ends at whitespace or Chinese
/// punctuation, not at a word boundary.
pub(crate) fn first_url(text: &str) -> Option<String> {
    let mut best: Option<(usize, &str)> = None;
    for prefix in ["http://", "https://"] {
        if let Some(at) = text.find(prefix) {
            if best.map(|(b, _)| at < b).unwrap_or(true) {
                best = Some((at, prefix));
            }
        }
    }
    let (at, _) = best?;
    let rest = &text[at..];
    let end = rest
        .find(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '。' | '，' | '、' | '；' | '：' | '！' | '？' | '）' | ')' | '”' | '"' | '\''
                )
        })
        .unwrap_or(rest.len());
    let url = rest[..end].trim_end_matches('.');
    if url.is_empty() {
        None
    } else {
        Some(url.to_string())
    }
}

/// Strip the `<external_content>` envelope the session puts around
/// an untrusted tool result, so the scripted model quotes the page
/// itself instead of the fence. Text without the envelope passes
/// through unchanged.
pub(crate) fn unwrap_fence(text: &str) -> String {
    let Some(after_open) = text.strip_prefix("<external_content") else {
        return text.to_string();
    };
    let Some(after_tag) = after_open.find('>').map(|i| &after_open[i + 1..]) else {
        return text.to_string();
    };
    let after_disclaimer = after_tag
        .strip_prefix('\n')
        .unwrap_or(after_tag)
        .lines()
        .skip(1)
        .collect::<Vec<_>>()
        .join("\n");
    after_disclaimer
        .strip_suffix("</external_content>")
        .map(|s| s.trim_end().to_string())
        .unwrap_or(after_disclaimer)
}
