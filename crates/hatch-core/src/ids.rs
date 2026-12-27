//! Identifier helpers.
//!
//! Stable ids are content-addressed (SHA-256 of the parts), which is what makes
//! re-running a workflow idempotent: the same mail always maps to the same id and
//! the same approval always maps to the same idempotency key.

use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Full hex SHA-256 digest of the parts, separated by an ASCII unit separator.
pub fn digest(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            h.update([0x1f]);
        }
        h.update(p.as_bytes());
    }
    hex::encode(h.finalize())
}

/// Full hex SHA-256 digest of raw bytes.
pub fn digest_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Deterministic id: `prefix_<16 hex chars>`.
pub fn stable_id(prefix: &str, parts: &[&str]) -> String {
    format!("{prefix}_{}", &digest(parts)[..16])
}

/// Unique id for things that have no natural key (sessions, runs, grants).
pub fn random_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{nanos}:{n}:{}", std::process::id());
    format!("{prefix}_{}", &digest(&[&seed])[..16])
}

/// Separator between a recurring origin (a scheduled job, say) and one run
/// of it: `scheduled:daily#run:r1`. Each run is an operation of its own;
/// what one run did never stands for what the next one is asked to do.
pub const RUN_MARK: &str = "#run:";

/// The origin of run `run` of the recurring origin `base`.
pub fn run_origin(base: &str, run: &str) -> String {
    format!("{base}{RUN_MARK}{run}")
}

/// `origin` without the run it names, if any (see [`RUN_MARK`]).
pub fn origin_base(origin: &str) -> &str {
    origin.split_once(RUN_MARK).map_or(origin, |(base, _)| base)
}

/// Whether two origins of work in one conversation are the same run: the
/// same origin, or two origins neither of which names a run (a chat turn
/// and a later wake-up of the same conversation, say). Runs of a recurring
/// origin are distinct from each other and from everything else.
pub fn same_run(a: &str, b: &str) -> bool {
    a == b || (!a.contains(RUN_MARK) && !b.contains(RUN_MARK))
}

/// Prefixes of the origins under which one conversation is entered, each
/// followed by its session id: the command line, the product API and a
/// wake-up.
const CONVERSATION_ENTRIES: [&str; 3] = ["chat:", "api:", "wake:"];

/// Every origin the conversation of `origin` can act under, in a fixed
/// order; only `origin` itself when it is no conversation.
pub fn conversation_origins(origin: &str) -> Vec<String> {
    CONVERSATION_ENTRIES
        .iter()
        .find_map(|entry| origin.strip_prefix(entry))
        .filter(|session| !session.is_empty())
        .map_or_else(
            || vec![origin.to_string()],
            |session| CONVERSATION_ENTRIES.iter().map(|entry| format!("{entry}{session}")).collect(),
        )
}

/// Whether two origins are the same one, or entries of one conversation.
/// What was done through one entry stands for the others.
pub fn same_conversation(a: &str, b: &str) -> bool {
    a == b || conversation_origins(a).iter().any(|origin| origin == b)
}

#[cfg(test)]
#[path = "../tests/unit/ids.rs"]
mod tests;
