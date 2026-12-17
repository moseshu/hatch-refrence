//! Assembling a Chat Completions stream (`stream: true`) into a response.
//!
//! Text arrives as `choices[0].delta.content`; tool calls arrive as fragments
//! keyed by `index` whose `function.arguments` strings must be concatenated;
//! usage comes in a final chunk with empty `choices` when
//! `stream_options.include_usage` is set.

use super::common::{parse_arguments, truncation_error};
use super::openai_compat::parse_usage;
use crate::stream::{StreamEvent, StreamSink};
use crate::types::{ChatResponse, ToolCall, Usage};
use crate::LlmError;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default, Debug)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
    announced: bool,
}

#[derive(Default, Debug)]
pub(crate) struct ChatStreamState {
    text: String,
    calls: BTreeMap<u64, PartialCall>,
    finish: String,
    usage: Option<Usage>,
    model: String,
}

impl ChatStreamState {
    pub(crate) fn on_chunk(&mut self, v: &Value, sink: &mut StreamSink<'_>) -> Result<(), LlmError> {
        if let Some(usage) = parse_usage(v.get("usage")) {
            self.usage = Some(usage);
        }
        if let Some(err) = v.get("error") {
            return Err(LlmError::permanent(format!("stream error: {err}")).with_usage(self.usage));
        }
        if let Some(m) = v.get("model").and_then(Value::as_str) {
            if self.model.is_empty() {
                self.model = m.to_string();
            }
        }
        let Some(choices) = v.get("choices").and_then(Value::as_array) else {
            return Ok(());
        };
        for choice in choices {
            if let Some(f) = choice.get("finish_reason").and_then(Value::as_str) {
                self.finish = f.to_string();
            }
            let Some(delta) = choice.get("delta") else { continue };
            if let Some(t) = delta.get("content").and_then(Value::as_str) {
                if !t.is_empty() {
                    self.text.push_str(t);
                    sink(StreamEvent::TextDelta(t.to_string()));
                }
            }
            for (pos, frag) in delta.get("tool_calls").and_then(Value::as_array).into_iter().flatten().enumerate() {
                let index = frag.get("index").and_then(Value::as_u64).unwrap_or(pos as u64);
                let call = self.calls.entry(index).or_default();
                if let Some(id) = frag.get("id").and_then(Value::as_str) {
                    call.id = id.to_string();
                }
                if let Some(n) = frag.pointer("/function/name").and_then(Value::as_str) {
                    call.name.push_str(n);
                }
                if let Some(a) = frag.pointer("/function/arguments").and_then(Value::as_str) {
                    call.arguments.push_str(a);
                }
                if !call.announced && !call.name.is_empty() {
                    call.announced = true;
                    sink(StreamEvent::ToolCallStarted { name: call.name.clone() });
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self, sink: &mut StreamSink<'_>) -> Result<ChatResponse, LlmError> {
        if self.finish == "length" {
            return Err(truncation_error("finish_reason=length", self.usage));
        }
        let tool_calls: Vec<ToolCall> = self
            .calls
            .into_iter()
            .map(|(i, c)| ToolCall {
                id: if c.id.is_empty() { format!("call_{i}") } else { c.id },
                name: c.name,
                arguments: parse_arguments(Some(&Value::String(c.arguments))),
            })
            .collect();
        sink(StreamEvent::Done);
        Ok(ChatResponse {
            content: if self.text.is_empty() { None } else { Some(self.text) },
            tool_calls,
            usage: self.usage.unwrap_or_default(),
            model: self.model,
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/provider/chat_stream.rs"]
mod tests;
