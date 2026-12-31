//! Turn-end completeness self-check.
//!
//! The verification gate checks that claimed effects have evidence; it
//! never checks *coverage* — whether every sub-task in the user's
//! request was actually done ("copy A and B" → only A copied). This
//! module supplies the two pieces the turn loop needs to close that
//! gap generically:
//!
//! * [`is_side_effecting`] — distinguishes actions from lookups.
//!   An action or a multi-step lookup can precede an incomplete finish.
//! * [`completeness_note`] — the injected self-check message: the
//!   user's original request next to the list of actions already
//!   executed this turn, asking the model to verify coverage once
//!   before finishing. Recognition against an explicit list is an
//!   easier task than remembering while generating, so even the same
//!   (weak) model catches omissions it made minutes earlier.
//!
//! A second question goes with it: whether the user said something worth
//! remembering that was not saved. Turns with no other reason for a check
//! are asked that alone, see [`memory_note`].
//!
//! MCP tools carry class `FetchWeb`, so their results remain in the
//! transcript and aren't included in the action list below.

use hatch_policy::ActionClass;
use hatch_tools::{DispatchFacts, DispatchOutcome};

/// Cap on recorded actions per turn; beyond this the summary stops
/// growing (the check still fires, the list is just truncated).
pub const MAX_RECORDED_EFFECTS: usize = 32;

/// Review a finish after multiple lookup steps, even with no recorded actions.
/// This keeps ordinary single-step lookups on their normal path.
pub const MIN_LOOKUP_STEPS: usize = 2;

/// Prefix of the internal user-role message used for the completeness check.
pub const NOTE_PREFIX: &str = "(System self-check)\n";

const MAX_NOTE_CHARS: usize = 2400;

/// Whether a tool class changes state in the world (as opposed to
/// only reading). Mirrors the read-only set the streak tracker uses.
pub fn is_side_effecting(class: ActionClass) -> bool {
    !matches!(
        class,
        ActionClass::ReadPersonal | ActionClass::FetchWeb | ActionClass::BrowseLocal
    )
}

/// How a recorded action ended, as the check list shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectEnd {
    Done,
    /// The call reported an error: attempted is not done.
    Failed,
    /// Execution reported an error, but the write may have taken effect.
    ReportedError,
    /// Attempted, and nobody can tell whether it took effect. Calling this
    /// a failure would invite doing it again.
    Unknown,
    /// Refused because an earlier approval already holds the operation.
    Held,
}

impl EffectEnd {
    /// From dispatch's facts; `errored` is how the call's own text read,
    /// for calls handled outside dispatch.
    pub fn of(facts: Option<&DispatchFacts>, errored: bool) -> Self {
        match facts {
            Some(f) if f.outcome == DispatchOutcome::Unknown => EffectEnd::Unknown,
            Some(f) if f.error_kind.as_deref() == Some("unclear_operation") => EffectEnd::Held,
            Some(f) if f.outcome == DispatchOutcome::Failed && f.effect.uncertain() => {
                EffectEnd::ReportedError
            }
            _ if errored => EffectEnd::Failed,
            _ => EffectEnd::Done,
        }
    }
}

/// One recorded action, compactly rendered for the check list with how it
/// ended: the model must see the difference.
pub fn effect_summary(tool: &str, args_json: &str, end: EffectEnd) -> String {
    let mut s = format!("{tool}({})", clip_chars(args_json, 160));
    s.push_str(match end {
        EffectEnd::Done => "",
        EffectEnd::Failed => " (execution failed)",
        EffectEnd::ReportedError => {
            " (execution error, external effect unknown. Report what you observed. Check the original effect before suggesting a retry.)"
        }
        EffectEnd::Unknown => " (outcome unknown, may have taken effect: report it, do not repeat it)",
        EffectEnd::Held => " (not run: an earlier approval holds this operation)",
    });
    s
}

/// Actions sent back before running because their arguments needed
/// changing, until a later call of the same tool takes them up. Which tool
/// it was and why it was returned are the tool's business, not this list's.
#[derive(Default)]
pub(crate) struct ReturnedCalls {
    open: Vec<ReturnedCall>,
}

struct ReturnedCall {
    /// The exact call: tool name and canonical arguments.
    key: (String, String),
    step: usize,
    reason: String,
}

impl ReturnedCalls {
    /// Account for one call; `reason` is the message it was sent back with,
    /// `None` when it was not sent back. A call takes up one entry of its
    /// tool from an earlier step, preferring an identical call. Calls in the
    /// same step were written before the model read the reason, so they
    /// settle nothing. However the later call ends, that outcome replaces
    /// the entry: a denial or a failure must not read as open work.
    pub fn note(&mut self, key: &(String, String), step: usize, reason: Option<&str>) {
        let earlier = |r: &ReturnedCall| r.step < step && r.key.0 == key.0;
        let taken_up = self
            .open
            .iter()
            .position(|r| earlier(r) && r.key == *key)
            .or_else(|| self.open.iter().position(earlier));
        if let Some(index) = taken_up {
            self.open.remove(index);
        }
        if let Some(reason) = reason {
            if !self.open.iter().any(|r| r.key == *key) {
                self.open.push(ReturnedCall { key: key.clone(), step, reason: reason.to_string() });
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// One line per open call for the check list. The full reason is in the
    /// tool history; the line stays short enough to survive a long request.
    pub fn summaries(&self) -> Vec<String> {
        self.open
            .iter()
            .take(MAX_RECORDED_EFFECTS)
            .map(|r| {
                let reason = r.reason.split_whitespace().collect::<Vec<_>>().join(" ");
                format!(
                    "{} was returned, nothing ran. Correct it if still needed, or report it undone: {}",
                    r.key.0,
                    clip_chars(&reason, 80)
                )
            })
            .collect()
    }
}

/// Model calls a memory review can lead to: the question, the step after the
/// save, its completeness check and the answer.
pub(crate) const MEMORY_REVIEW_CALLS: u64 = 4;

/// What the model is asked when a turn is ending and nothing was saved. It
/// goes with every such review, whatever the user's wording: recognizing a
/// lasting statement is the model's judgement, not a word list's.
const MEMORY_QUESTION: &str = "Nothing was saved to memory this turn. If the user told you something that still holds after this reply (a fact, preference, commitment, or a standing rule for how you work or answer) and memory does not have it, save it with memory_add. One-off requests, directions for this reply, words they quote or pass on, and anything they asked you not to keep do not count. Never say something was saved or will be remembered when it was not.\n";

/// Asked once more when the reply called some other tool instead. Every tool
/// stays on offer: given `memory_add` alone, a model tends to use it.
pub(crate) const MEMORY_RETRY: &str = "No tool ran. Only memory_add can be used for this self-check. Answer it again: call memory_add if there is something to save. If not, reply with just: nothing to save.";

/// The question asked aside when a turn ends on conversation alone.
pub fn memory_note() -> String {
    format!(
        "{NOTE_PREFIX}{MEMORY_QUESTION}The answer above is your draft and has not been delivered. If there is something to save, call memory_add now and nothing else; you answer after that. If not, reply with just: nothing to save."
    )
}

/// The self-check message injected (as a system-trust user message)
/// when the model first tries to end a turn after actions or multiple lookups.
pub fn completeness_note(user_input: &str, effects: &[String]) -> String {
    review_note(user_input, effects, false)
}

pub(crate) fn review_note(user_input: &str, effects: &[String], memory_open: bool) -> String {
    const OMITTED_EFFECTS: &str = "- More actions in tool history.\n";
    const INSTRUCTIONS: &str = "Verify each requested outcome using the tool history. Lookups prepare deliverables. Answer in chat if that's all the user asked for. An approval proposal is a draft. Report failed writes as blocked. Do not repeat or requeue them unless explicitly requested.\n\
        For unattempted work, make the missing calls now when you have the facts and authority. Stay within scope and follow normal approvals. Ask for essential missing facts or report blockers. Avoid repeating completed work. If all outcomes are covered, give the final answer.";

    let reminder = if memory_open { MEMORY_QUESTION } else { "" };
    let request = clip_chars(user_input, 1500 - reminder.chars().count());
    let mut note = format!("{NOTE_PREFIX}{reminder}User request: \"{request}\"\nRecorded actions:\n");
    if effects.is_empty() {
        note.push_str("- No action recorded. Refer to lookup results.\n");
    }
    let mut remaining = MAX_NOTE_CHARS - note.chars().count() - INSTRUCTIONS.chars().count();
    for (index, effect) in effects.iter().enumerate() {
        let line_chars = effect.chars().count() + 3;
        // Keep room to point to the full tool history whenever another action follows.
        let marker_chars = if index + 1 < effects.len() {
            OMITTED_EFFECTS.chars().count()
        } else {
            0
        };
        if line_chars + marker_chars > remaining {
            note.push_str(OMITTED_EFFECTS);
            break;
        }
        note.push_str(&format!("- {effect}\n"));
        remaining -= line_chars;
    }
    note.push_str(INSTRUCTIONS);
    note
}

/// Char-boundary-safe truncation with an ellipsis marker.
fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
#[path = "../tests/unit/completeness.rs"]
mod tests;
