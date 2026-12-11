//! Model errors, classified so the router knows whether to retry.

use crate::types::Usage;
use std::fmt;
use std::time::Duration;

pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmErrorKind {
    /// Network failure, timeout, HTTP 429 or 5xx — worth one retry.
    Transient,
    /// HTTP 429 with an explicit delay before another request.
    RateLimited(Duration),
    /// The provider rejected the request because its context was too large.
    ContextOverflow,
    /// Bad request, auth failure, unparsable response — try the next model.
    Permanent,
    /// The configured call budget is exhausted — stop immediately.
    Budget,
    /// The endpoint refused the streaming form of the request before sending
    /// anything; the same request may succeed buffered.
    StreamRejected,
    /// The backend answered but the answer is unusable (empty: no text and
    /// no tool calls). The router retries once, then stops — it does not
    /// fall through to the next model on a backend that produced nothing.
    Backend,
    /// Provider stopped before completing its output. Partial tool calls are unusable.
    Truncated,
    /// Stopped on request (Ctrl-C, parent cancelled) — never retried.
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmError {
    pub kind: LlmErrorKind,
    pub message: String,
    /// Usage supplied by the provider for this failed attempt, when available.
    pub usage: Option<Usage>,
}

impl LlmError {
    pub fn transient(m: impl Into<String>) -> Self {
        LlmError { kind: LlmErrorKind::Transient, message: m.into(), usage: None }
    }
    pub(crate) fn rate_limited(delay: Duration, detail: &str) -> Self {
        let seconds = delay.as_secs().saturating_add(u64::from(delay.subsec_nanos() > 0));
        let mut message = format!("HTTP 429: Retry-After {seconds}s");
        if delay > MAX_RETRY_AFTER {
            message.push_str(&format!(" exceeds the {}s wait limit", MAX_RETRY_AFTER.as_secs()));
        }
        if !detail.is_empty() {
            message.push_str(": ");
            message.push_str(detail);
        }
        LlmError { kind: LlmErrorKind::RateLimited(delay), message, usage: None }
    }
    pub fn context_overflow(m: impl Into<String>) -> Self {
        LlmError { kind: LlmErrorKind::ContextOverflow, message: m.into(), usage: None }
    }
    pub fn permanent(m: impl Into<String>) -> Self {
        LlmError { kind: LlmErrorKind::Permanent, message: m.into(), usage: None }
    }
    pub fn budget(m: impl Into<String>) -> Self {
        LlmError { kind: LlmErrorKind::Budget, message: m.into(), usage: None }
    }
    pub fn stream_rejected(m: impl Into<String>) -> Self {
        LlmError { kind: LlmErrorKind::StreamRejected, message: m.into(), usage: None }
    }
    pub fn backend(m: impl Into<String>) -> Self {
        LlmError { kind: LlmErrorKind::Backend, message: m.into(), usage: None }
    }
    pub fn truncated(m: impl Into<String>) -> Self {
        LlmError { kind: LlmErrorKind::Truncated, message: m.into(), usage: None }
    }
    pub fn cancelled(m: impl Into<String>) -> Self {
        LlmError { kind: LlmErrorKind::Cancelled, message: m.into(), usage: None }
    }
    pub fn with_usage(mut self, usage: Option<Usage>) -> Self {
        self.usage = usage;
        self
    }
    pub fn is_cancelled(&self) -> bool {
        self.kind == LlmErrorKind::Cancelled
    }
    pub fn is_budget(&self) -> bool {
        self.kind == LlmErrorKind::Budget
    }
    pub fn is_truncated(&self) -> bool {
        self.kind == LlmErrorKind::Truncated
    }
    pub fn is_rate_limited(&self) -> bool {
        matches!(self.kind, LlmErrorKind::RateLimited(_))
    }
    pub fn is_context_overflow(&self) -> bool {
        self.kind == LlmErrorKind::ContextOverflow
    }
    /// The provider or transport failed before a usable model result was returned.
    pub fn is_provider_failure(&self) -> bool {
        matches!(
            self.kind,
            LlmErrorKind::Transient | LlmErrorKind::Permanent | LlmErrorKind::StreamRejected
                | LlmErrorKind::RateLimited(_) | LlmErrorKind::ContextOverflow
        )
    }
    /// Empty answer: the backend produced no text and no tool calls.
    pub fn is_backend(&self) -> bool {
        self.kind == LlmErrorKind::Backend
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for LlmError {}

impl From<LlmError> for hatch_core::Error {
    fn from(e: LlmError) -> Self {
        if e.is_cancelled() {
            hatch_core::Error::Cancelled(e.message)
        } else {
            hatch_core::Error::Model(e.to_string())
        }
    }
}
