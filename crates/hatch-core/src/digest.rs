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
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn key_order_and_whitespace_do_not_change_the_version() {
        let a: Value = serde_json::from_str(r#"{"b": [1, {"y": 2, "x": "é"}], "a": null}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{ "a" : null , "b" : [ 1 , { "x" : "é" , "y" : 2 } ] }"#).unwrap();
        assert_eq!(canonical_json(&a), r#"{"a":null,"b":[1,{"x":"é","y":2}]}"#);
        assert_eq!(version_digest("t", &a), version_digest("t", &b));
    }

    #[test]
    fn content_array_order_and_domain_change_the_version() {
        let base = json!({"required": ["a", "b"], "description": "x"});
        let d = version_digest("t", &base);
        assert!(d.starts_with(DIGEST_PREFIX));
        assert_ne!(d, version_digest("t", &json!({"required": ["b", "a"], "description": "x"})));
        assert_ne!(d, version_digest("t", &json!({"required": ["a", "b"], "description": "x "})));
        assert_ne!(d, version_digest("u", &base));
        // Escaping is part of the canonical form: a key containing a quote
        // cannot be confused with two keys.
        assert_ne!(
            version_digest("t", &json!({"a\",\"b": 1})),
            version_digest("t", &json!({"a": 1, "b": 1}))
        );
    }

    #[test]
    fn short_form_is_display_only() {
        assert_eq!(short("sha256:0123456789abcdef"), "0123456789ab");
        assert_eq!(short("abc"), "abc");
    }
}
