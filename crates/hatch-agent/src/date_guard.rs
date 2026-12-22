//! Date consistency for scheduling proposals.
//!
//! A model can name the right day in words and still put another date
//! in the call: asked on a Saturday for "下周一", one proposed the
//! Tuesday after and told the user "下周一（12月22日）". Before a call
//! that schedules something at a start time is dispatched, its local
//! date is compared with the dates the user named this turn — the
//! request, plus answers the user gave to `ask_user`. A date the user
//! named in no reading is returned to the model, once, with the dates
//! the user's words resolve to. The same call repeated unchanged in a
//! later step, after the model has read that message, goes through: the
//! user may have asked to move an event by a day, or named a deadline
//! rather than the day itself, and the decision stays the model's. A
//! copy in the same step is returned too, since the model wrote it before
//! seeing the correction. A request that names no date is never checked.

use chrono::NaiveDate;
use chrono_tz::Tz;
use hatch_core::relative_dates::{date_mentions, weekday_zh, DateMention};
use hatch_core::time::Timestamp;
use hatch_llm::ToolCall;
use std::collections::HashMap;

/// The local start date `call` proposes, when it schedules something
/// at a start time and the start parses (otherwise the tool itself
/// reports the bad argument).
pub fn proposed_date(call: &ToolCall, tz: &Tz) -> Option<NaiveDate> {
    let start = match call.name.as_str() {
        "propose_event" => call.arguments.get("start")?.as_str()?,
        _ => return None,
    };
    let at = hatch_tools::builtin::parse_user_time(start, tz).ok()?;
    Some(at.with_timezone(tz).date_naive())
}

/// Per-turn state: the calls already returned, with the step that first
/// returned each.
#[derive(Default)]
pub struct DateGuard {
    warned: HashMap<(String, String), usize>,
}

impl DateGuard {
    /// The refusal for `call` when its date is none of the dates
    /// `user_texts` name, resolved against the local date of `now`.
    /// `call` is what would be proposed. `key` identifies the call the
    /// model made exactly (tool and canonical arguments): the same one, or
    /// the control call that revises a proposal into `call`. It is the one
    /// the model is told to repeat. `step` is the model step that made it;
    /// a call returned in an earlier step is let through.
    pub fn check(
        &mut self,
        call: &ToolCall,
        key: &(String, String),
        step: usize,
        user_texts: &[&str],
        now: &Timestamp,
        tz: &Tz,
    ) -> Option<String> {
        let date = proposed_date(call, tz)?;
        let today = now.with_timezone(tz).date_naive();
        let mentions: Vec<DateMention> =
            user_texts.iter().flat_map(|text| date_mentions(text, today)).collect();
        if mentions.is_empty() || mentions.iter().any(|m| m.names(date)) {
            return None;
        }
        let first = *self.warned.entry(key.clone()).or_insert(step);
        if first < step {
            return None;
        }
        Some(refusal(&key.0, date, &mentions))
    }
}

/// The message returned instead of dispatching the call.
pub fn refusal(tool: &str, date: NaiveDate, mentions: &[DateMention]) -> String {
    let named: Vec<String> = mentions
        .iter()
        .map(|m| format!("\"{}\" = {}", m.text, m.describe()))
        .collect();
    format!(
        "ERROR: [date_check] Not submitted: the start date {} ({}) is not a date the user named. \
         The user's date words resolve to: {}. Correct the start using the date reference in the \
         system prompt and call {tool} again. If this date is intended (for example the user asked \
         to move the event or gave a deadline rather than the day), repeat the same call unchanged \
         and it will be submitted.",
        date.format("%Y-%m-%d"),
        weekday_zh(date),
        named.join("; ")
    )
}

#[cfg(test)]
#[path = "../tests/unit/date_guard.rs"]
mod tests;
