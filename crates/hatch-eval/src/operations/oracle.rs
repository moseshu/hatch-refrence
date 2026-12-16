//! Pipeline tapes exercise the same tools and independent scoring as live runs.

use super::OperationsWorld;
use crate::oracle::is_user_turn;
use hatch_core::{Error, Result};
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, LlmError, Role, ToolCall, Usage};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Deserialize)]
struct Tape {
    steps: Vec<Vec<Call>>,
    answer: Value,
}

#[derive(Deserialize)]
struct Call {
    tool: String,
    arguments: Value,
}

pub(super) fn model(world: &OperationsWorld) -> Result<Arc<FnModel>> {
    let scripts: BTreeMap<String, Tape> =
        serde_json::from_str(&crate::isolation::read_text(world.dir.join("pipeline.json"))?)?;
    let mut by_prompt = BTreeMap::new();
    for task in &world.tasks {
        let tape = scripts
            .get(&task.id)
            .ok_or_else(|| Error::Invalid(format!("no pipeline tape for {}", task.id)))?;
        let steps = tape
            .steps
            .iter()
            .enumerate()
            .map(|(step, calls)| {
                calls
                    .iter()
                    .enumerate()
                    .map(|(index, call)| ToolCall {
                        id: format!("ops-{step}-{index}"),
                        name: call.tool.clone(),
                        arguments: call.arguments.clone(),
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        by_prompt.insert(task.prompt.clone(), (steps, tape.answer.to_string()));
    }
    Ok(Arc::new(FnModel::new(
        "operations-oracle",
        move |request| {
            let prompt = request
                .messages
                .iter()
                .find(|message| is_user_turn(message))
                .map(|message| message.text_content())
                .unwrap_or_default();
            let (steps, answer) = by_prompt
                .get(&prompt)
                .ok_or_else(|| LlmError::permanent("operations oracle: unknown task"))?;
            let step = request
                .messages
                .iter()
                .filter(|message| message.role == Role::Assistant && !message.tool_calls.is_empty())
                .count();
            let mut response = steps.get(step).map_or_else(
                || ChatResponse::text(answer),
                |calls| ChatResponse::calls(calls.clone()),
            );
            response.usage = Usage {
                prompt_tokens: request
                    .messages
                    .iter()
                    .map(|message| {
                        hatch_core::tokens::estimate_tokens(&message.text_content()) as u64
                    })
                    .sum(),
                completion_tokens: 40,
                ..Default::default()
            };
            Ok(response)
        },
    )))
}
