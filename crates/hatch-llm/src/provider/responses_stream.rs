//! Assembling a Responses API stream.
//!
//! Text arrives as `response.output_text.delta`; a tool call is announced by
//! `response.output_item.added` (type `function_call`) and finished by
//! `response.output_item.done`. The terminal `response.completed` /
//! `response.incomplete` event carries the full response object. Completed
//! responses use the buffered parser. Explicit incomplete events reject all
//! partial output.

use super::common::truncation_error;
use super::openai_responses::{function_call, parse_usage, OpenAiResponses};
use crate::stream::{StreamEvent, StreamSink};
use crate::types::{ChatResponse, ToolCall, Usage};
use crate::LlmError;
use serde_json::Value;

#[derive(Default, Debug)]
pub(crate) struct ResponsesStreamState {
    text: String,
    calls: Vec<ToolCall>,
    model: String,
    final_response: Option<Value>,
}

impl ResponsesStreamState {
    /// Handle one event; returns `Ok(false)` once the stream is complete.
    pub(crate) fn on_event(&mut self, v: &Value, sink: &mut StreamSink<'_>) -> Result<bool, LlmError> {
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "response.output_text.delta" => {
                if let Some(d) = v.get("delta").and_then(Value::as_str) {
                    self.text.push_str(d);
                    sink(StreamEvent::TextDelta(d.to_string()));
                }
            }
            "response.output_item.added" => {
                if v.pointer("/item/type").and_then(Value::as_str) == Some("function_call") {
                    let name = v.pointer("/item/name").and_then(Value::as_str).unwrap_or("").to_string();
                    sink(StreamEvent::ToolCallStarted { name });
                }
            }
            "response.output_item.done" => {
                if let Some(item) = v.get("item").filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call")) {
                    self.calls.push(function_call(item, self.calls.len()));
                }
            }
            "response.created" | "response.in_progress" => {
                if let Some(m) = v.pointer("/response/model").and_then(Value::as_str) {
                    self.model = m.to_string();
                }
            }
            "response.incomplete" => {
                let reason = v.pointer("/response/incomplete_details/reason").and_then(Value::as_str).unwrap_or("unknown");
                return Err(truncation_error(
                    &format!("status=incomplete, reason={reason}"),
                    parse_usage(v.pointer("/response/usage")),
                ));
            }
            "response.completed" => {
                if let Some(r) = v.get("response") {
                    self.final_response = Some(r.clone());
                }
                return Ok(false);
            }
            "response.failed" | "error" => {
                let detail = v.pointer("/response/error").or_else(|| v.get("error")).or_else(|| v.get("message"));
                let usage = parse_usage(v.pointer("/response/usage")).or_else(|| parse_usage(v.get("usage")));
                return Err(LlmError::permanent(format!("stream error: {}", detail.cloned().unwrap_or(Value::Null))).with_usage(usage));
            }
            _ => {}
        }
        Ok(true)
    }

    pub(crate) fn finish(self, sink: &mut StreamSink<'_>) -> Result<ChatResponse, LlmError> {
        let r = match self.final_response {
            Some(v) => OpenAiResponses::parse_response(&v)?,
            None => {
                if self.text.trim().is_empty() && self.calls.is_empty() {
                    return Err(truncation_error("stream ended without output", None));
                }
                ChatResponse {
                    content: if self.text.is_empty() { None } else { Some(self.text) },
                    tool_calls: self.calls,
                    usage: Usage::default(),
                    model: self.model,
                }
            }
        };
        sink(StreamEvent::Done);
        Ok(r)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/provider/responses_stream.rs"]
mod tests;
