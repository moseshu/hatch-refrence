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

/// The self-check message injected (as a system-trust user message)
/// when the model first tries to end a turn after actions or multiple lookups.
pub fn completeness_note(user_input: &str, effects: &[String]) -> String {
    const OMITTED_EFFECTS: &str = "- More actions in tool history.\n";
    const INSTRUCTIONS: &str = "Verify each requested outcome using the tool history. Lookups prepare deliverables. Answer in chat if that's all the user asked for. An approval proposal is a draft. Report failed writes as blocked. Do not repeat or requeue them unless explicitly requested.\n\
        For unattempted work, make the missing calls now when you have the facts and authority. Stay within scope and follow normal approvals. Ask for essential missing facts or report blockers. Avoid repeating completed work. If all outcomes are covered, give the final answer.";

    let request = clip_chars(user_input, 1500);
    let mut note = format!("{NOTE_PREFIX}User request: \"{request}\"\nRecorded actions:\n");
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
