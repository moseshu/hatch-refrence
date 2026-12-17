//! Chat-time drain of due compaction jobs.
//!
//! The daemon owns compaction jobs when it is running; when it is not,
//! the chat process runs the pending job for its own session in a
//! detached thread so the summary lands for the next turn. If this
//! process exits first (e.g. one-shot `ask`), the job stays pending and
//! is picked up by the next turn or the daemon — the turn itself never
//! waits for a model summary.

use crate::app::App;

/// Run this session's due compaction job in a detached thread, if any.
/// Best effort: every failure mode just leaves the job pending.
pub(crate) fn drain_compaction(app: &App, session: &str) {
    let Ok(Some(name)) =
        hatch_agent::worker::compaction_due(&app.db, session, &hatch_core::time::now())
    else {
        return;
    };
    let home = app.home.clone();
    std::thread::spawn(move || {
        let now = hatch_core::time::now();
        let Ok(app) = App::open(Some(&home)) else {
            return;
        };
        let Ok(engine) = crate::sched::engine(&app) else {
            return;
        };
        let _ = engine.run_now(&name, &now, &hatch_core::CancelToken::new());
    });
}

#[cfg(test)]
#[path = "../../tests/unit/commands/chat_drain.rs"]
mod tests;
