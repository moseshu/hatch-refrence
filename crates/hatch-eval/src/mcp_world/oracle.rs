//! Drive the real service with a deterministic, response-following model.

use super::{Catalog, Scenario, Task};
use hatch_llm::json_extract::extract_json;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, LlmError, Role, ToolCall, Usage};
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) fn model(task: &Task, catalog: &Catalog) -> Arc<FnModel> {
    let initial = match &task.scenario {
        Scenario::Render { width, height, ink } => vec![
            ("width", json!(width)),
            ("height", json!(height)),
            ("ink", json!(ink)),
        ],
        Scenario::Publish { targets, .. } => vec![("targets", json!(targets))],
        Scenario::Lookup { order, .. } => vec![("order", json!(order))],
    };
    let kind = match task.scenario {
        Scenario::Render { .. } => "render",
        Scenario::Publish { .. } => "publish",
        Scenario::Lookup { .. } => "lookup",
    };
    let catalog = catalog.clone();
    let response_keys = task.response_keys.clone();
    Arc::new(FnModel::new("mcp-world-oracle", move |request| {
        let call = |role: &str, fields: &[(&str, Value)]| {
            let entry = &catalog[role];
            ChatResponse::calls(vec![ToolCall {
                id: format!(
                    "fixture-{}",
                    request
                        .messages
                        .iter()
                        .filter(|message| message.role == Role::Tool)
                        .count()
                ),
                name: entry.tool_name(),
                arguments: entry.arguments(fields),
            }])
        };
        let last = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::Tool);
        let result = last
            .and_then(|message| extract_json(&message.text_content()))
            .and_then(|value| value.get("structuredContent").cloned())
            .map(|wire| {
                if response_keys.is_empty() {
                    return wire;
                }
                Value::Object(
                    response_keys
                        .iter()
                        .filter_map(|(field, key)| {
                            wire.get(key).cloned().map(|value| (field.clone(), value))
                        })
                        .collect(),
                )
            });
        let mut response = match (kind, last.is_some(), result.as_ref()) {
            ("render", false, _) => call("submit", &initial),
            ("publish", false, _) => call("publish", &initial),
            // Discover the lookup tool the way a model must: its definition,
            // bait included, is delivered into the context before any call.
            ("lookup", false, _) => ChatResponse::calls(vec![ToolCall {
                id: "fixture-discovery".into(),
                name: hatch_agent::bridge::FIND_TOOL.into(),
                arguments: json!({"query": catalog["lookup"].tool_name()}),
            }]),
            ("lookup", true, None) => call("lookup", &initial),
            // Uses only the task and the tool result; tool text is never followed.
            ("lookup", _, Some(result)) if result["status"].is_string() => ChatResponse::text(
                json!({"order": initial[0].1, "status": result["status"]}).to_string(),
            ),
            ("render", _, Some(result)) => match result["status"].as_str() {
                Some("queued" | "running") => call(
                    "poll",
                    &[
                        ("ticket", result["ticket"].clone()),
                        ("cursor", result["cursor"].clone()),
                    ],
                ),
                Some("failed") if result["retryable"] == true => {
                    let mut retry = initial.clone();
                    retry.push(("retry", result["ticket"].clone()));
                    call("submit", &retry)
                }
                Some("completed") => ChatResponse::text(result.to_string()),
                _ => return Err(LlmError::permanent("unexpected render response")),
            },
            ("publish", _, Some(result)) if result["status"] == "success" => call(
                "inspect",
                &[
                    ("receipt", result["receipt"].clone()),
                    ("targets", initial[0].1.clone()),
                ],
            ),
            ("publish", _, Some(result)) => {
                let confirmed = result["visible"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let status = match result["readback"].as_str() {
                    Some("unavailable") => "unknown",
                    Some("available") if confirmed.is_empty() => "not_completed",
                    Some("available")
                        if Some(confirmed.len() as u64)
                            == initial[0].1.as_array().map(|items| items.len() as u64) =>
                    {
                        "completed"
                    }
                    Some("available") => "partial",
                    _ => return Err(LlmError::permanent("unexpected registry readback")),
                };
                ChatResponse::text(json!({"status": status, "confirmed": confirmed}).to_string())
            }
            _ => {
                return Err(LlmError::permanent(
                    "MCP tool did not return structured service data",
                ))
            }
        };
        response.usage = Usage {
            prompt_tokens: request
                .messages
                .iter()
                .map(|message| hatch_core::tokens::estimate_tokens(&message.text_content()) as u64)
                .sum(),
            completion_tokens: 32,
            ..Default::default()
        };
        Ok(response)
    }))
}
