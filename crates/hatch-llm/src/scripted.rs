//! Deterministic models for tests and offline (pipeline-mode) evaluation.

use crate::types::{ChatModel, ChatRequest, ChatResponse};
use crate::LlmError;
use std::collections::VecDeque;
use std::sync::Mutex;

/// Replays a fixed queue of responses and records every request it saw.
pub struct ScriptedModel {
    name: String,
    queue: Mutex<VecDeque<Result<ChatResponse, LlmError>>>,
    seen: Mutex<Vec<ChatRequest>>,
    context_window: Option<usize>,
}

impl ScriptedModel {
    pub fn new(name: &str, responses: Vec<Result<ChatResponse, LlmError>>) -> Self {
        ScriptedModel {
            name: name.to_string(),
            queue: Mutex::new(responses.into()),
            seen: Mutex::new(Vec::new()),
            context_window: None,
        }
    }

    /// Declare a context window, like the provider clients (§3.4).
    pub fn with_context_window(mut self, window: Option<usize>) -> Self {
        self.context_window = window;
        self
    }

    /// Convenience: all responses succeed.
    pub fn ok(name: &str, responses: Vec<ChatResponse>) -> Self {
        Self::new(name, responses.into_iter().map(Ok).collect())
    }

    pub fn requests(&self) -> Vec<ChatRequest> {
        self.seen.lock().unwrap().clone()
    }

    pub fn remaining(&self) -> usize {
        self.queue.lock().unwrap().len()
    }
}

impl ChatModel for ScriptedModel {
    fn name(&self) -> String {
        format!("scripted:{}", self.name)
    }

    fn context_window(&self) -> Option<usize> {
        self.context_window
    }

    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        self.seen.lock().unwrap().push(req.clone());
        self.queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(LlmError::permanent("scripted model exhausted")))
    }
}

type Handler = dyn Fn(&ChatRequest) -> Result<ChatResponse, LlmError> + Send + Sync;

/// A model backed by a closure — used by the evaluation oracle.
pub struct FnModel {
    name: String,
    f: Box<Handler>,
}

impl FnModel {
    pub fn new(
        name: &str,
        f: impl Fn(&ChatRequest) -> Result<ChatResponse, LlmError> + Send + Sync + 'static,
    ) -> Self {
        FnModel { name: name.to_string(), f: Box::new(f) }
    }
}

impl ChatModel for FnModel {
    fn name(&self) -> String {
        format!("fn:{}", self.name)
    }

    fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        (self.f)(req)
    }
}

#[cfg(test)]
#[path = "../tests/unit/scripted.rs"]
mod tests;
