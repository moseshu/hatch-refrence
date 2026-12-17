use super::*;

#[test]
fn loopback_needs_no_token_but_off_loopback_does() {
    let loopback: SocketAddr = "127.0.0.1:8787".parse().unwrap();
    assert!(check_api_bind(loopback, false).is_ok());
    assert!(check_api_bind(loopback, true).is_ok());
    let lan: SocketAddr = "192.168.1.10:8787".parse().unwrap();
    assert!(check_api_bind(lan, false).is_err());
    assert!(check_api_bind(lan, true).is_ok());
}

#[test]
fn env_token_is_used_when_no_vault_token() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var(API_TOKEN_ENV, "env-token-123");
    assert_eq!(
        resolve_api_token(dir.path()).as_deref(),
        Some("env-token-123")
    );
    std::env::remove_var(API_TOKEN_ENV);
    assert_eq!(resolve_api_token(dir.path()), None);
}
