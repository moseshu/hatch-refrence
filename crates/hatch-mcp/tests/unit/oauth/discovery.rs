use super::*;

#[test]
fn www_authenticate_resource_metadata() {
    let h = r#"Bearer resource_metadata="https://example.com/.well-known/oauth-protected-resource", realm="mcp""#;
    assert_eq!(
        resource_metadata_url(h).as_deref(),
        Some("https://example.com/.well-known/oauth-protected-resource")
    );
    assert_eq!(resource_metadata_url("Bearer realm=\"x\""), None);
    assert_eq!(resource_metadata_url(""), None);
}

#[test]
fn origin_parsing() {
    assert_eq!(
        origin_of("https://example.com:8443/mcp").as_deref(),
        Some("https://example.com:8443")
    );
    assert_eq!(
        origin_of("http://127.0.0.1:8080/").as_deref(),
        Some("http://127.0.0.1:8080")
    );
    assert_eq!(origin_of("not-a-url"), None);
    assert_eq!(origin_of("https://"), None);
}
