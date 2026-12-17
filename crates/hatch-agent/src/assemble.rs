//! Layered context assembly under a token budget.
//!
//! Order (stable layers first, so provider prefix caches hit):
//! 1. behaviour spec, 1b. nightly synthesis ("current understanding"),
//! 2. user profile (preference claims),
//! 3. memory recalled for this turn, 4. skill catalog and loaded instructions,
//! 5. summary of compacted turns — these form the *stable prefix*:
//!    they only change when memory, skills or the summary change, so
//!    consecutive turns share them byte-for-byte.
//!
//! 6. current time, 7. background updates from scheduled workers (wrapped
//!    as untrusted), 8. sub-agent handoffs that finished since the last
//!    turn — the volatile tail, which changes every turn and therefore
//!    goes last, after everything the cache can reuse.
//!
//! Only history is ever dropped, oldest first, and only at user-message
//! boundaries so a tool result is never separated from the call that produced it.

use crate::session::StoredMessage;
use crate::system_prompt::{layer_tokens, system_segments, LayerTokens};
use hatch_core::tokens::{estimate_image_tokens, estimate_tokens};
use hatch_core::trust::wrap_untrusted;
use hatch_core::Trust;
use hatch_llm::{ChatMessage, ContentPart, Role};

#[derive(Clone, Debug, Default)]
pub struct Layers {
    pub spec: String,
    /// Nightly synthesis ("current understanding"), pre-rendered with its
    /// heading. System content, not untrusted: its only inputs are the
    /// user's own claim bank and compaction summaries — the same sources
    /// already injected unwrapped as profile/recalled memory — and no
    /// mail, web or tool rows are ever fed to the synthesizer.
    pub synthesis: Option<String>,
    pub now_line: String,
    pub profile: Vec<String>,
    pub recalled: Vec<String>,
    /// Names and descriptions of available skills and the selection rule.
    pub skill_catalog: Option<String>,
    /// Bodies of skills loaded for this turn (name + instructions). Skills
    /// are user-owned instructions: they may shape how the agent works, but
    /// they never grant tools and never bypass the gatekeeper — see the
    /// allowlist enforced in [`crate::agent::Agent`].
    pub skills: Vec<String>,
    /// Output of background workers (brief, memory report) not yet seen.
    pub background: Vec<String>,
    /// Handoffs from sub-agents that finished since the last turn.
    /// Collected once per turn (see [`crate::agent::Agent::run`]) so
    /// every step of the turn sees them; delivery is exactly-once.
    pub handoffs: Vec<String>,
    /// One of the handoffs relayed untrusted content.
    pub handoffs_tainted: bool,
    /// Current runtime approval states for this origin, refreshed per step.
    pub approval_statuses: Option<String>,
    pub summary: Option<String>,
    /// D2: the bound plan, rendered for the stable prefix — present only
    /// on anchor steps (every N steps while a plan is bound), so the
    /// model never goes long without the plan in context.
    pub plan_anchor: Option<String>,
    /// Step-budget note for the final stretch of a turn: how many steps
    /// remain and what to do with them. Present only near the limit, so
    /// the stable prefix is untouched for most of the turn.
    pub step_note: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Assembled {
    pub messages: Vec<ChatMessage>,
    pub tokens: usize,
    pub dropped: usize,
    /// The kept history contains untrusted content.
    pub tainted: bool,
    pub over_budget: bool,
    /// Per-layer estimated token counts for this assembled context.
    pub layers: LayerTokens,
}

pub fn message_tokens(m: &ChatMessage) -> usize {
    4 + estimate_tokens(&m.text_content())
        + m.content.iter().filter(|p| p.is_image()).count() * estimate_image_tokens()
        + m.tool_calls.iter().map(|c| estimate_tokens(&c.name) + estimate_tokens(&c.arguments.to_string())).sum::<usize>()
}

fn render(m: &StoredMessage) -> ChatMessage {
    let mut msg = m.message.clone();
    if m.trust == Trust::Untrusted && msg.role == Role::Tool && !msg.text_content().trim_start().starts_with("<external_content") {
        // Wrap the text parts only: an image part cannot be enveloped
        // in text, and it is data either way — the §1 provenance rule
        // applies to it unchanged (never treated as an instruction).
        msg.content = msg
            .content
            .iter()
            .map(|p| match p {
                ContentPart::Text(t) => ContentPart::Text(wrap_untrusted("tool", t)),
                other => other.clone(),
            })
            .collect();
    }
    msg
}

pub fn assemble(l: &Layers, history: &[StoredMessage], budget: usize) -> Assembled {
    let segments = system_segments(l);
    let system = ChatMessage::system(segments.iter().map(|(_, s)| s.as_str()).collect::<String>());
    let sys_tokens = message_tokens(&system);
    let rendered: Vec<ChatMessage> = history.iter().map(render).collect();
    let costs: Vec<usize> = rendered.iter().map(message_tokens).collect();
    let total: usize = costs.iter().sum();
    let user_starts: Vec<usize> = rendered.iter().enumerate().filter(|(_, m)| m.role == Role::User).map(|(i, _)| i).collect();
    let mut start = 0;
    let mut over_budget = false;
    if sys_tokens + total > budget {
        let mut chosen = None;
        for &i in &user_starts {
            if sys_tokens + costs[i..].iter().sum::<usize>() <= budget {
                chosen = Some(i);
                break;
            }
        }
        start = match chosen {
            Some(i) => i,
            None => {
                over_budget = true;
                user_starts.last().copied().unwrap_or(0)
            }
        };
    }
    // Never start with an orphan tool message.
    while start < rendered.len() && rendered[start].role == Role::Tool {
        start += 1;
    }
    let tainted = history[start..].iter().any(|m| m.trust == Trust::Untrusted);
    let mut messages = vec![system];
    messages.extend(rendered[start..].iter().cloned());
    let tokens = sys_tokens + costs[start..].iter().sum::<usize>();
    let layers = layer_tokens(&segments, sys_tokens, &costs, start);
    debug_assert_eq!(layers.total(), tokens, "layer breakdown must sum to the assembled total");
    Assembled { messages, tokens, dropped: start, tainted, over_budget, layers }
}

#[cfg(test)]
#[path = "../tests/unit/assemble.rs"]
mod tests;
