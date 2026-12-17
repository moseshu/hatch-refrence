use super::*;

#[test]
fn validate_rejects_non_loopback_and_bad_upstream() {
    let ok = ProxyConfig::new(
        "127.0.0.1:8199".parse().unwrap(),
        "https://api.example.com/v1".into(),
        PathBuf::from("/tmp/x.jsonl"),
    );
    assert!(ok.validate().is_ok());
    assert_eq!(
        ok.upstream_url("/responses", "a=1"),
        "https://api.example.com/v1/responses?a=1"
    );
    assert_eq!(
        ok.upstream_url("/responses", ""),
        "https://api.example.com/v1/responses"
    );
    let mut bad = ok.clone();
    bad.bind = "0.0.0.0:8199".parse().unwrap();
    assert!(bad.validate().is_err());
    let mut bad = ok.clone();
    bad.upstream_base_url = "api.example.com/v1".into();
    assert!(bad.validate().is_err());
}
