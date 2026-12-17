//! Memory context shared by the turn loop and process sub-agents.

use crate::config::RecallMode;
use hatch_core::time::Timestamp;
use hatch_memory::{Claim, MemoryStore};

/// Tags that put a claim in the fixed profile injected every turn.
pub const PROFILE_TAGS: [&str; 3] = ["preference", "profile", "style"];
/// How many profile claims (oldest first) are injected.
pub const PROFILE_LIMIT: usize = 12;
const RECALL_LIMIT: usize = 5;

/// The fixed profile lines and the recalled lines for one turn.
pub(crate) fn memory_context(
    mem: &MemoryStore,
    query: &str,
    now: &Timestamp,
    mode: RecallMode,
) -> (Vec<String>, Vec<String>) {
    let mut claims = mem
        .with_tags(&PROFILE_TAGS, now)
        .unwrap_or_else(|error| {
            mem.audit("profile_claims_failed", &error.to_string());
            Vec::new()
        });
    let profile = claims
        .iter()
        .take(PROFILE_LIMIT)
        .map(|c| format!("[{}] {}", c.id, c.text))
        .collect();
    let recalled = match mode {
        RecallMode::Off => Vec::new(),
        RecallMode::Auto => {
            claims.truncate(PROFILE_LIMIT);
            recall(mem, query, &claims, RECALL_LIMIT + claims.len(), now)
        }
        // Pre-a891e66: all tagged claims excluded, top 5 taken first.
        RecallMode::LegacyExcludeAllTagged => recall(mem, query, &claims, RECALL_LIMIT, now),
    };
    (profile, recalled)
}

/// Recall claims relevant to this turn (BM25 keyword search, k = 5).
/// Never fails: a memory error means "no recall", never a failed turn.
/// No hits means no lines at all — the caller renders nothing.
///
/// P2: claims that actually enter the context are marked used
/// (`last_used_at`), so later turns rank them as recently used. A plain
/// search never marks anything — searching is not using.
///
/// `fetch` is how many ranked hits to read before dropping `exclude`;
/// each excluded claim can consume at most one ranked slot.
fn recall(mem: &MemoryStore, query: &str, exclude: &[Claim], fetch: usize, now: &Timestamp) -> Vec<String> {
    let hits = match mem.search(query, fetch, now) {
        Ok(hits) => hits,
        Err(e) => {
            // Degrade to "no recall" as before, but leave a trace.
            mem.audit("recall_failed", &e.to_string());
            return Vec::new();
        }
    };
    let hits: Vec<(Claim, f64)> = hits
        .into_iter()
        .filter(|(c, _)| !exclude.iter().any(|p| p.id == c.id))
        .take(RECALL_LIMIT)
        .collect();
    let ids: Vec<String> = hits.iter().map(|(c, _)| c.id.clone()).collect();
    let _ = mem.mark_used(&ids, now);
    hits.into_iter()
        .map(|(c, _)| {
            let tag = if c.trust.is_untrusted() {
                "（来源不可信）"
            } else {
                ""
            };
            format!(
                "[{}] {}（来源 {}，置信度 {:.2}，记于 {}）{tag}",
                c.id,
                c.text,
                c.source,
                c.confidence,
                c.created_at.format("%Y-%m-%d")
            )
        })
        .collect()
}

#[cfg(test)]
#[path = "../tests/unit/recall.rs"]
mod tests;
