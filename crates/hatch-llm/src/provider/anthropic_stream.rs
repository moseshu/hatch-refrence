//! Assembling a Messages API stream.
//!
//! `message_start` carries the model and input usage; `content_block_start`
//! opens a text or `tool_use` block; `content_block_delta` brings
//! `text_delta` or `input_json_delta` fragments; `message_delta` carries the
//! final output-token count; `message_stop` ends the stream.

use super::common::{parse_arguments, truncation_error, u64_at};
use crate::stream::{StreamEvent, StreamSink};
use crate::types::{ChatResponse, ToolCall, Usage};
use crate::LlmError;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug)]
enum Block {
    Text,
    Tool { id: String, name: String, json: String },
    Other,
}

#[derive(Default, Debug)]
pub(crate) struct AnthropicStreamState {
    text: String,
    blocks: BTreeMap<u64, Block>,
    input_tokens: u64,
    cache_read: u64,
    output_tokens: u64,
    truncated: bool,
    model: String,
}

impl AnthropicStreamState {
    /// Handle one event; returns `Ok(false)` at `message_stop`.
    pub(crate) fn on_event(&mut self, v: &Value, sink: &mut StreamSink<'_>) -> Result<bool, LlmError> {
        let index = v.get("index").and_then(Value::as_u64).unwrap_or(0);
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                let m = v.get("message");
                self.model = m.and_then(|m| m.get("model")).and_then(Value::as_str).unwrap_or("").to_string();
                self.input_tokens = u64_at(m, "/usage/input_tokens");
                self.cache_read = u64_at(m, "/usage/cache_read_input_tokens");
                self.output_tokens = u64_at(m, "/usage/output_tokens");
            }
            "content_block_start" => {
                let b = v.get("content_block");
                let block = match b.and_then(|b| b.get("type")).and_then(Value::as_str) {
                    Some("text") => Block::Text,
                    Some("tool_use") => {
                        let name = b.and_then(|b| b.get("name")).and_then(Value::as_str).unwrap_or("").to_string();
                        sink(StreamEvent::ToolCallStarted { name: name.clone() });
                        Block::Tool {
                            id: b.and_then(|b| b.get("id")).and_then(Value::as_str).unwrap_or("").to_string(),
                            name,
                            json: String::new(),
                        }
                    }
                    _ => Block::Other,
                };
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let d = v.get("delta");
                match (d.and_then(|d| d.get("type")).and_then(Value::as_str), self.blocks.get_mut(&index)) {
                    (Some("text_delta"), _) => {
                        let t = d.and_then(|d| d.get("text")).and_then(Value::as_str).unwrap_or("");
                        if !t.is_empty() {
                            self.text.push_str(t);
                            sink(StreamEvent::TextDelta(t.to_string()));
                        }
                    }
                    (Some("input_json_delta"), Some(Block::Tool { json, .. })) => {
                        json.push_str(d.and_then(|d| d.get("partial_json")).and_then(Value::as_str).unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                let out = u64_at(Some(v), "/usage/output_tokens");
                if out > 0 {
                    self.output_tokens = out;
                }
                self.truncated |= v.pointer("/delta/stop_reason").and_then(Value::as_str) == Some("max_tokens");
            }
            "message_stop" => return Ok(false),
            "error" => {
                return Err(LlmError::permanent(format!("stream error: {}", v.get("error").cloned().unwrap_or(Value::Null))));
            }
            _ => {} // ping, content_block_stop
        }
        Ok(true)
    }

    pub(crate) fn finish(self, sink: &mut StreamSink<'_>) -> Result<ChatResponse, LlmError> {
        let usage = Usage {
            prompt_tokens: self.input_tokens + self.cache_read,
            completion_tokens: self.output_tokens,
            cached_tokens: self.cache_read,
            ..Default::default()
        };
        if self.truncated {
            return Err(truncation_error("stop_reason=max_tokens", Some(usage)));
        }
        let tool_calls = self
            .blocks
            .into_values()
            .filter_map(|b| match b {
                Block::Tool { id, name, json } => Some(ToolCall { id, name, arguments: parse_arguments(Some(&Value::String(json))) }),
                _ => None,
            })
            .collect();
        sink(StreamEvent::Done);
        Ok(ChatResponse {
            content: if self.text.is_empty() { None } else { Some(self.text) },
            tool_calls,
            usage,
            model: self.model,
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/provider/anthropic_stream.rs"]
mod tests;
