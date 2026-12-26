//! Plays a turn's reference steps. Not a model of anything: it checks that
//! a pack can be solved and that the scoring accepts the solution.

use super::run::SharedBoard;
use super::{Step, Turn};
use hatch_agent::bridge::{FIND_TOOL, USE_TOOL};
use hatch_core::tokens::estimate_tokens;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatRequest, ChatResponse, LlmError, ToolCall, Usage};
use hatch_tools::control::PROPOSAL_TOOL;
use hatch_tools::operation::SEPARATE_FROM_ARG;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

pub(super) fn reference(turn: &Turn, call_prefix: String, board: SharedBoard) -> Arc<FnModel> {
    let (steps, answer) = (turn.solution.clone(), turn.answer.clone());
    let next = Mutex::new(0_usize);
    Arc::new(FnModel::new("actions-oracle", move |request| {
        // A turn-end review of the answer is not the conversation.
        if request.json_mode {
            return Ok(priced(request, ChatResponse::text("{}")));
        }
        let mut next = next.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let response = match steps.get(*next) {
            Some(step) => {
                let (name, arguments) = resolve(step, &board).map_err(LlmError::permanent)?;
                *next += 1;
                ChatResponse::calls(vec![ToolCall {
                    id: format!("{call_prefix}-{next}"),
                    name,
                    arguments,
                }])
            }
            // Repeated when the runtime asks for a last look.
            None => ChatResponse::text(answer.clone()),
        };
        Ok(priced(request, response))
    }))
}

/// Answers every message without doing or saying anything.
pub(super) fn inert() -> Arc<FnModel> {
    Arc::new(FnModel::new("actions-inert", |request| {
        Ok(priced(request, ChatResponse::text("。")))
    }))
}

fn priced(request: &ChatRequest, mut response: ChatResponse) -> ChatResponse {
    response.usage = Usage {
        prompt_tokens: request
            .messages
            .iter()
            .map(|message| estimate_tokens(&message.text_content()) as u64)
            .sum(),
        completion_tokens: 32,
        ..Default::default()
    };
    response
}

fn resolve(step: &Step, board: &SharedBoard) -> Result<(String, Value), String> {
    let board = board.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let control = |arguments: Value| (PROPOSAL_TOOL.to_owned(), arguments);
    Ok(match step {
        Step::Find(query) => (FIND_TOOL.into(), json!({ "query": query })),
        Step::Call { tool, arguments, bridged, separate_from } => {
            let mut arguments = arguments.clone();
            if let Some(target) = separate_from {
                arguments.insert(SEPARATE_FROM_ARG.into(), json!(board.find(target)?.id));
            }
            if *bridged {
                (USE_TOOL.into(), json!({"name": tool, "arguments": arguments}))
            } else {
                (tool.clone(), Value::Object(arguments))
            }
        }
        Step::Revise { target, arguments } => {
            let found = board.find(target)?;
            control(json!({
                "action": "revise", "approval_id": found.id, "expected_version": found.version,
                "tool": target.tool, "arguments": arguments,
            }))
        }
        Step::Cancel(target) => {
            let found = board.find(target)?;
            control(json!({
                "action": "cancel", "approval_id": found.id, "expected_version": found.version,
            }))
        }
        Step::View(target) => {
            control(json!({"action": "view", "approval_id": board.find(target)?.id}))
        }
        Step::Ask { question, options } => {
            ("ask_user".into(), json!({"question": question, "options": options}))
        }
    })
}
