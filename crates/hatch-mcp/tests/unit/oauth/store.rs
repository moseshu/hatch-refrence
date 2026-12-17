use super::*;

fn tmp_home() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn sample_config() -> OAuthConfig {
    OAuthConfig {
        server_url: "https://example.com/mcp".into(),
        client_id: "hatch".into(),
        scopes: vec!["mcp:tools".into()],
        authorization_endpoint: "https://example.com/oauth/authorize".into(),
        token_endpoint: "https://example.com/oauth/token".into(),
    }
}

fn sample_tokens() -> OAuthTokens {
    OAuthTokens {
        access_token: "access-123".into(),
        refresh_token: Some("refresh-456".into()),
        expires_at: Some(1_800_000_000),
    }
}

#[test]
fn config_and_tokens_live_in_separate_files() {
    let home = tmp_home();
    let store = OAuthStore::new(home.path(), "srv").unwrap();
    store.save_config(&sample_config()).unwrap();
    store.save_tokens(&sample_tokens()).unwrap();
    assert_ne!(store.config_path(), store.tokens_path());
    assert_eq!(store.load_config().unwrap().unwrap(), sample_config());
    assert_eq!(store.load_tokens().unwrap().unwrap(), sample_tokens());
    // The token file holds only token fields — no server URL, no
    // client id, no endpoints.
    let raw = fs::read_to_string(store.tokens_path()).unwrap();
    assert!(!raw.contains("example.com"), "token file must not hold config: {raw}");
    assert!(!raw.contains("hatch"), "token file must not hold the client id");
    let cfg_raw = fs::read_to_string(store.config_path()).unwrap();
    assert!(!cfg_raw.contains("access-123"), "config file must not hold tokens");
}

#[test]
#[cfg(unix)]
fn files_are_0600_and_dir_is_0700() {
    use std::os::unix::fs::PermissionsExt;
    let home = tmp_home();
    let store = OAuthStore::new(home.path(), "srv").unwrap();
    store.save_config(&sample_config()).unwrap();
    store.save_tokens(&sample_tokens()).unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&store.dir), 0o700);
    assert_eq!(mode(&store.config_path()), 0o600);
    assert_eq!(mode(&store.tokens_path()), 0o600);
}

#[test]
fn missing_files_read_as_none_and_corrupt_is_an_error() {
    let home = tmp_home();
    let store = OAuthStore::new(home.path(), "srv").unwrap();
    assert!(store.load_config().unwrap().is_none());
    assert!(store.load_tokens().unwrap().is_none());
    store.save_tokens(&sample_tokens()).unwrap();
    fs::write(store.tokens_path(), "{not json").unwrap();
    assert!(store.load_tokens().is_err(), "corrupt tokens must fail, not wipe");
    assert!(store.load_config().unwrap().is_none(), "config untouched by bad tokens");
}

#[test]
fn bad_server_names_are_rejected() {
    let home = tmp_home();
    assert!(OAuthStore::new(home.path(), "../escape").is_err());
    assert!(OAuthStore::new(home.path(), "").is_err());
    assert!(OAuthStore::new(home.path(), "a/b").is_err());
    assert!(OAuthStore::new(home.path(), "ok-name_1").is_ok());
}

#[test]
fn freshness_uses_the_margin() {
    let t = OAuthTokens { access_token: "x".into(), refresh_token: None, expires_at: Some(1000) };
    assert!(t.is_fresh(900, 60)); // 100s left > 60s margin
    assert!(!t.is_fresh(950, 60)); // 50s left < 60s margin
    assert!(!OAuthTokens::default().is_fresh(0, 60));
    let no_exp = OAuthTokens { access_token: "x".into(), refresh_token: None, expires_at: None };
    assert!(no_exp.is_fresh(9_999_999, 60), "no expiry known: server 401s if dead");
}
