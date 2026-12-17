use super::*;

#[test]
fn stable_ids_are_deterministic_and_separator_aware() {
    assert_eq!(stable_id("m", &["a", "b"]), stable_id("m", &["a", "b"]));
    assert_ne!(stable_id("m", &["ab", ""]), stable_id("m", &["a", "b"]));
    assert!(stable_id("m", &["x"]).starts_with("m_"));
}

#[test]
fn random_ids_differ() {
    assert_ne!(random_id("r"), random_id("r"));
}
