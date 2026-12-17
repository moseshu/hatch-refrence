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

#[cfg(test)]
#[path = "../tests/unit/ids.rs"]
mod tests;
