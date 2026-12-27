//! Workspace-wide error type.

/// Every fallible operation in hatch returns this error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid input: {0}")]
    Invalid(String),
    /// The request is well formed, but the current state of what it names
    /// does not allow it: a stale version, a task that already ended, a
    /// name already taken. Reading the state again may show how to go on.
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("policy denied: {0}")]
    Denied(String),
    #[error("secret material rejected: {0}")]
    SecretRejected(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("model error: {0}")]
    Model(String),
    #[error("connector error: {0}")]
    Connector(String),
    #[error("config error: {0}")]
    Config(String),
    #[error("sandbox: {0}")]
    Sandbox(String),
    /// Stopped on request (Ctrl-C, parent cancelled). Not a failure.
    #[error("cancelled: {0}")]
    Cancelled(String),
    /// A quota refused the write (artifact limits, ...). The message
    /// names the limit, the current usage and the cap.
    #[error("quota exceeded: {0}")]
    QuotaExceeded(String),
    /// The action may or may not have taken effect — the supplier
    /// answered with a timeout, a dropped connection, or no receipt
    /// at all. Never retry automatically and never record it as
    /// done or as a definite failure: it goes to human
    /// reconciliation. Deliberately not transient (`is_transient`
    /// stays false): a retry could duplicate the side effect.
    #[error("outcome unknown: {0}")]
    UnknownOutcome(String),
    /// The action ran and part of it took effect: some items landed,
    /// others did not. Never safe to replay as a whole.
    #[error("partially applied: {0}")]
    PartiallyApplied(String),
    /// Refused right before the effect, with nothing sent: the executor's
    /// last check found that what was approved may no longer be current
    /// (a definition, an identity or a trust record changed after the
    /// version gate). Not a failure of the action itself: the approval
    /// executor closes the attempt and decides from the current version
    /// again, exactly as before the attempt (void the approval and its
    /// grants when the change is confirmed, fail it when the version
    /// cannot be determined).
    ///
    /// `observed` carries what that last check saw (executor-specific,
    /// e.g. a configuration reading): a change it confirmed is recorded
    /// from that observation, never re-discovered from a later reading that
    /// may already have changed back. `None` when it saw nothing certain.
    #[error("not attempted: {reason}")]
    NotAttempted {
        reason: String,
        observed: Option<serde_json::Value>,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Convenience alias.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// [`Error::NotAttempted`] with nothing certain observed.
    pub fn not_attempted(reason: impl Into<String>) -> Self {
        Error::NotAttempted { reason: reason.into(), observed: None }
    }

    /// Short machine-readable kind, used in audit logs and receipts.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Invalid(_) => "invalid",
            Error::Conflict(_) => "conflict",
            Error::NotFound(_) => "not_found",
            Error::Denied(_) => "denied",
            Error::SecretRejected(_) => "secret_rejected",
            Error::Storage(_) => "storage",
            Error::Model(_) => "model",
            Error::Sandbox(_) => "sandbox",
            Error::Cancelled(_) => "cancelled",
            Error::QuotaExceeded(_) => "quota_exceeded",
            Error::UnknownOutcome(_) => "unknown_outcome",
            Error::PartiallyApplied(_) => "partially_applied",
            Error::NotAttempted { .. } => "not_attempted",
            Error::Connector(_) => "connector",
            Error::Config(_) => "config",
            Error::Io(_) => "io",
            Error::Json(_) => "json",
        }
    }

    /// Whether this failure is transient: a network wobble, a timeout, or
    /// a remote end that is not ready yet — worth a bounded retry (see
    /// [`crate::retry::retry_transient`]).
    ///
    /// Only [`Error::Io`] can be transient (see [`io_is_transient`]).
    /// Everything else is permanent: retrying a config error, a permission
    /// refusal, a missing file, a rejected secret, a quota, a bad model
    /// reply, or a sandbox setup failure cannot succeed, so it fails
    /// closed at once. Model 429/5xx classification stays with the
    /// router (`hatch-llm` owns model retry); this method never
    /// second-guesses it, so [`Error::Model`] is permanent here.
    /// [`Error::Cancelled`] is not a failure at all and is never transient.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Io(e) => io_is_transient(e),
            _ => false,
        }
    }

    /// Stopped on request, not a failure: never retried, never reported
    /// as one.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Error::Cancelled(_))
    }
}

/// Whether one I/O error is a transient network/timeout cause.
///
/// The raw errno wins when present: `ErrorKind::NotFound` covers both a
/// missing binary (ENOENT — permanent config) and a failed DNS lookup,
/// so the kind alone cannot tell them apart. Unknown errnos default to
/// permanent (fail closed). Errno values are the Linux numbers; hatch
/// only spawns processes on Unix.
pub fn io_is_transient(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if let Some(code) = e.raw_os_error() {
        // EINTR | EAGAIN | EPIPE | ENETUNREACH | ECONNABORTED |
        // ECONNRESET | ETIMEDOUT | ECONNREFUSED | EHOSTDOWN | EHOSTUNREACH
        return matches!(code, 4 | 11 | 32 | 101 | 103 | 104 | 110 | 111 | 112 | 113);
    }
    matches!(
        e.kind(),
        ErrorKind::TimedOut
            | ErrorKind::Interrupted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::WouldBlock
    )
}

#[cfg(test)]
#[path = "../tests/unit/error.rs"]
mod tests;
