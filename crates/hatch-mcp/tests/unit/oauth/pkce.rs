use super::*;

#[test]
fn verifier_is_43_chars_of_base64url() {
    let v = new_verifier();
    assert_eq!(v.len(), 43, "32 bytes -> 43 base64url chars");
    assert!(
        v.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "verifier must be base64url without padding: {v}"
    );
    assert_ne!(new_verifier(), v, "two verifiers must differ");
}

#[test]
fn challenge_is_s256_not_the_verifier() {
    // RFC 7636 appendix B test vector.
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    assert_eq!(
        challenge_s256(verifier),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    let v = new_verifier();
    let c = challenge_s256(&v);
    assert_eq!(c.len(), 43);
    assert_ne!(c, v, "an S256 challenge is never the verifier itself");
    assert_eq!(challenge_s256(&v), c, "challenge is deterministic");
}

#[test]
fn state_is_32_hex_chars() {
    let s = new_state();
    assert_eq!(s.len(), 32);
    assert!(s.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(new_state(), s);
}
