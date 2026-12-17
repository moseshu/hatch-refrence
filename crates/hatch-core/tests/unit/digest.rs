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
