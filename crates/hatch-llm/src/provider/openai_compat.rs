//! Chat Completions compatible provider (`POST {base_url}/chat/completions`).

use super::chat_stream::ChatStreamState;
use super::common::{parse_arguments, sse_json, truncation_error, u64_at};
use super::http::{post_json, post_sse};
use super::wire_content;
use crate::stream::{emit_response, StreamSink};
use crate::types::{ChatModel, ChatRequest, ChatResponse, Role, ToolCall, Usage};
use crate::LlmError;
use serde_json::{json, Map, Value};
use std::fmt;
use std::time::Duration;

pub struct OpenAiCompatible {
    pub label: String,
    pub base_url: String,
    pub model: String,
    api_key: String,
    pub timeout: Duration,
    /// Context window in tokens, from static configuration (§3.4).
    /// `None` = the model does not declare one.
    pub context_window: Option<usize>,
}

impl fmt::Debug for OpenAiCompatible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatible")
            .field("label", &self.label)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

impl OpenAiCompatible {
    pub fn new(label: &str, base_url: &str, model: &str, api_key: String) -> Self {
        OpenAiCompatible {
            label: label.to_string(),
            base_url: base_url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            api_key,
            timeout: Duration::from_secs(120),
            context_window: None,
        }
    }

    /// Declare the model's context window (static configuration, §3.4).
    pub fn with_context_window(mut self, window: Option<usize>) -> Self {
        self.context_window = window;
        self
    }

    /// Request body in the Chat Completions wire format.
    ///
    /// Text-only messages serialize exactly as before (a plain string;
    /// `null` for an empty assistant message that only carries tool
    /// calls). A message with image parts serializes as a content array
    /// of `text` / `image_url` parts. One exception: a *tool* message
    /// cannot carry images — the API only accepts text there — so its
    /// image parts are sent as a trailing user message right after it,
    /// with a caption tying the picture to the tool result above it.
    pub fn build_body(&self, req: &ChatRequest) -> Value {
        let messages: Vec<Value> = req
            .messages
            .iter()
            .flat_map(|m| {
                let text = m.text_content();
                match m.role {
                    Role::Assistant if !m.tool_calls.is_empty() => vec![json!({
                        "role": "assistant",
                        "content": if text.is_empty() && !m.has_images() { Value::Null } else { wire_content::chat_content(m) },
                        "tool_calls": m.tool_calls.iter().map(|c| json!({
                            "id": c.id,
                            "type": "function",
                            "function": {"name": c.name, "arguments": c.arguments.to_string()}
                        })).collect::<Vec<_>>()
                    })],
                    Role::Tool if m.has_images() => vec![
                        json!({
                            "role": "tool",
                            "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
                            "content": text
                        }),
                        json!({"role": "user", "content": wire_content::chat_image_followup(m)}),
                    ],
                    Role::Tool => vec![json!({
                        "role": "tool",
                        "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
                        "content": text
                    })],
                    r => vec![json!({"role": r.as_str(), "content": wire_content::chat_content(m)})],
                }
            })
            .collect();
        let mut body = Map::new();
        body.insert("model".into(), json!(self.model));
        body.insert("messages".into(), Value::Array(messages));
        if !req.tools.is_empty() {
            body.insert(
                "tools".into(),
                Value::Array(
                    req.tools
                        .iter()
                        .map(|t| json!({"type": "function", "function": {
                            "name": t.name, "description": t.description, "parameters": t.parameters}}))
                        .collect(),
                ),
            );
        }
        if let Some(t) = req.temperature {
            body.insert("temperature".into(), json!(t));
        }
        if let Some(n) = req.max_tokens {
            body.insert("max_tokens".into(), json!(n));
        }
        if req.json_mode {
            body.insert("response_format".into(), json!({"type": "json_object"}));
        }
        if let Some(effort) = &req.reasoning_effort {
            body.insert("reasoning_effort".into(), json!(effort));
        }
        Value::Object(body)
    }

    /// Parse a Chat Completions response.
    pub fn parse_response(v: &Value) -> Result<ChatResponse, LlmError> {
        let usage = parse_usage(v.get("usage"));
        if v.pointer("/choices/0/finish_reason").and_then(Value::as_str) == Some("length") {
            return Err(truncation_error("finish_reason=length", usage));
        }
        let msg = v
            .pointer("/choices/0/message")
            .ok_or_else(|| LlmError::permanent("response has no choices[0].message").with_usage(usage))?;
        let content = msg.get("content").and_then(Value::as_str).map(str::to_string);
        let tool_calls: Vec<ToolCall> = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .map(|(i, c)| ToolCall {
                        id: c.get("id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("call_{i}")),
                        name: c.pointer("/function/name").and_then(Value::as_str).unwrap_or("").to_string(),
                        arguments: parse_arguments(c.pointer("/function/arguments")),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let model = v.get("model").and_then(Value::as_str).unwrap_or("").to_string();
        Ok(ChatResponse { content, tool_calls, usage: usage.unwrap_or_default(), model })
    }
}

/// Usage block of a Chat Completions response or final stream chunk.
pub(crate) fn parse_usage(u: Option<&Value>) -> Option<Usage> {
    let u = Some(u.filter(|value| value.is_object())?);
    Some(Usage {
        prompt_tokens: u64_at(u, "/prompt_tokens"),
        completion_tokens: u64_at(u, "/completion_tokens"),
        cached_tokens: u64_at(u, "/prompt_tokens_details/cached_tokens").max(u64_at(u, "/prompt_cache_hit_tokens")),
        reasoning_tokens: u64_at(u, "/completion_tokens_details/reasoning_tokens"),
    })
}

impl ChatModel for OpenAiCompatible {
    fn name(&self) -> String {
        format!("{}:{}", self.label, self.model)
    }

    fn context_window(&self) -> Option<usize> {
        self.context_window
    }

    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        let url = format!("{}/chat/completions", self.base_url);
        let auth = format!("Bearer {}", self.api_key);
        let v = post_json(&url, &[("Authorization", &auth)], &self.build_body(req), self.timeout)?;
        let mut r = Self::parse_response(&v)?;
        if r.model.is_empty() {
            r.model = self.model.clone();
        }
        Ok(r)
    }

    fn chat_stream(&self, req: &ChatRequest, sink: &mut StreamSink<'_>) -> Result<ChatResponse, LlmError> {
        let url = format!("{}/chat/completions", self.base_url);
        let auth = format!("Bearer {}", self.api_key);
        let mut body = self.build_body(req);
        body["stream"] = json!(true);
        body["stream_options"] = json!({"include_usage": true});
        let mut state = ChatStreamState::default();
        let mut buffered: Option<ChatResponse> = None;
        post_sse(&url, &[("Authorization", &auth)], &body, &mut |ev| {
            if ev.event.as_deref() == Some("__json__") {
                let r = Self::parse_response(&sse_json(&ev.data)?)?;
                emit_response(&r, sink);
                buffered = Some(r);
                return Ok(false);
            }
            if ev.data.trim() == "[DONE]" {
                return Ok(false);
            }
            state.on_chunk(&sse_json(&ev.data)?, sink)?;
            Ok(true)
        })?;
        let mut r = match buffered {
            Some(r) => r,
            None => state.finish(sink)?,
        };
        if r.model.is_empty() {
            r.model = self.model.clone();
        }
        Ok(r)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/provider/openai_compat.rs"]
mod tests;
