//! Bounded retry for setup operations: spawning a sub-agent child or a
//! sandbox helper. A transient failure (see [`crate::Error::is_transient`])
//! is retried; a permanent one fails closed at once. The helper never
//! decides what the caller does after the attempts run out — it only
//! reports the last error and how many attempts ran, so the caller keeps
//! its own fallback (the in-process path for sub-agents, the honest error
//! text for sandboxed commands).
//!
//! Only setup steps are retried here: nothing has executed yet, so a
//! retry cannot repeat a side effect. Model calls have their own retry
//! in the router; this helper must not be used for them.

use std::time::Duration;

/// Maximum attempts for one setup operation, including the first try.
pub const MAX_ATTEMPTS: usize = 3;

/// Fixed pause between attempts in production. Tests pass
/// [`Duration::ZERO`] so no test ever sleeps for real.
pub const RETRY_BACKOFF: Duration = Duration::from_millis(50);

/// Run `attempt` until it succeeds or fails permanently, at most
/// [`MAX_ATTEMPTS`] attempts in total for transient failures. Returns the
/// last outcome and the attempt count: 1 means the failure was permanent
/// (or the first try succeeded), [`MAX_ATTEMPTS`] means a transient
/// failure was retried until the budget ran out.
pub fn retry_transient<T, E, F>(
    mut attempt: F,
    is_transient: impl Fn(&E) -> bool,
    backoff: Duration,
) -> (std::result::Result<T, E>, usize)
where
    F: FnMut() -> std::result::Result<T, E>,
{
    let mut attempts = 0;
    loop {
        attempts += 1;
        match attempt() {
            Ok(v) => return (Ok(v), attempts),
            Err(e) => {
                if is_transient(&e) && attempts < MAX_ATTEMPTS {
                    if !backoff.is_zero() {
                        std::thread::sleep(backoff);
                    }
                    continue;
                }
                return (Err(e), attempts);
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/retry.rs"]
mod tests;
