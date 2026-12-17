use super::*;

impl McpSetup {
    /// Listed tools trusted at their current version: the only ones offered.
    pub fn tools(&self) -> Vec<(String, ToolInfo)> {
        self.listed
            .iter()
            .filter(|(server, info)| self.trusted_epoch(server, info).is_some())
            .cloned()
            .collect()
    }

    /// Tools of connected servers withheld until the user reviews them
    /// (`hatch mcp review`).
    pub fn held(&self) -> Vec<hatch_mcp::TrustRecord> {
        hatch_mcp::TrustStore::new(&self.db)
            .list(Some(hatch_mcp::TrustState::Held))
            .unwrap_or_default()
            .into_iter()
            .filter(|r| self.identities.contains_key(&r.server))
            .collect()
    }
}

#[test]
fn env_model_overrides_config_and_never_touches_disk() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var(crate::config::ENV_BASE_URL, "http://127.0.0.1:9/v1");
    std::env::set_var(crate::config::ENV_MODEL, "test-model");
    std::env::set_var(crate::config::ENV_API_KEY, "sk-test-not-real-123456");
    let app = App::open(Some(dir.path())).unwrap();
    let router = app
        .router(Limits {
            max_calls: Some(2),
            max_tokens: Some(800),
            reasoning_effort: None,
        })
        .unwrap();
    assert_eq!(router.chain(Workload::Triage)[0].name(), "env:test-model");
    std::env::remove_var(crate::config::ENV_BASE_URL);
    std::env::remove_var(crate::config::ENV_MODEL);
    std::env::remove_var(crate::config::ENV_API_KEY);
    assert!(
        app.router(app.default_limits()).is_err(),
        "no models without env or config"
    );
    assert!(!dir.path().join("config.toml").exists());
    // Default sender is the outbox, never SMTP.
    app.sender(false).unwrap();
    assert!(app.outbox_dir().exists());
}

#[test]
fn sender_kind_selects_gmail_only_when_configured() {
    assert_eq!(sender_kind(false, "gmail"), SenderKind::Gmail);
    assert_eq!(sender_kind(false, "smtp"), SenderKind::Smtp);
    assert_eq!(sender_kind(false, "outbox"), SenderKind::Outbox);
    assert_eq!(sender_kind(false, ""), SenderKind::Outbox);
    assert_eq!(sender_kind(false, "carrier-pigeon"), SenderKind::Outbox);
    // A dry run never sends for real, whatever is configured.
    assert_eq!(sender_kind(true, "gmail"), SenderKind::Outbox);
    assert_eq!(sender_kind(true, "smtp"), SenderKind::Outbox);
}
