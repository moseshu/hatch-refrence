//! Version digests: one canonical form for "the definition the user saw".
//!
//! Approvals, standing grants and third-party tool definitions bind to a
//! version of what was reviewed. A version is the SHA-256 of a value's
//! canonical JSON, tagged with a domain so digests of different kinds of
//! things never collide. Canonical means object keys sorted recursively and
//! no insignificant whitespace, so a re-sent definition that differs only
//! in key order or formatting keeps its version. Array order is kept: it
//! can carry meaning, and treating a reordering as a change is the safe
//! side.
//!
//! A digest only detects observable changes to the value it covers. It
//! says nothing about whether a remote implementation still matches its
//! description.

use serde_json::Value;

/// Prefix of every version digest, naming the hash.
pub const DIGEST_PREFIX: &str = "sha256:";

/// The canonical JSON text of `v`: object keys sorted recursively, no
/// whitespace, strings and numbers in serde_json's own encoding.
pub fn canonical_json(v: &Value) -> String {
    let mut out = String::new();
    write_canonical(v, &mut out);
    out
}

fn write_canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*k).clone()).to_string());
                out.push(':');
                write_canonical(&map[*k], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// `sha256:<hex>` of `domain` and the canonical JSON of `v`.
///
/// `domain` names what is being versioned (`hatch.tool`, `hatch.policy`,
/// `mcp.tool`, ...); the same value under two domains has two digests.
pub fn version_digest(domain: &str, v: &Value) -> String {
    format!(
        "{DIGEST_PREFIX}{}",
        crate::ids::digest(&[domain, &canonical_json(v)])
    )
}

/// The first 12 hex characters of a digest, for display only. Never
/// compare short forms to decide anything.
pub fn short(digest: &str) -> &str {
    let hex = digest.strip_prefix(DIGEST_PREFIX).unwrap_or(digest);
    hex.get(..12).unwrap_or(hex)
}

#[cfg(test)]
#[path = "../tests/unit/digest.rs"]
mod tests;
