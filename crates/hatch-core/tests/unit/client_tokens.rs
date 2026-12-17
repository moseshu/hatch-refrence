use super::*;

/// Test kind (own prefix); exercises the generic code.
struct TestKind;
impl ClientKind for TestKind {
    const TOKEN_PREFIX: &'static str = "hatch_test_";
    const ID_PREFIX: &'static str = "test_client";
}

fn tmp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("hatch-core-test-{name}-{}.json", std::process::id()))
}

#[test]
fn create_authenticate_revoke_round_trip() {
    let path = tmp_path("roundtrip");
    let _ = fs::remove_file(&path);
    let mut reg = ClientRegistry::<TestKind>::load(&path).unwrap();
    assert_eq!(reg.active_count(), 0);
    let (rec, token) = reg.create("claude-desktop", vec![Scope::Read]).unwrap();
    assert!(token.starts_with("hatch_test_"));
    assert_eq!(rec.name, "claude-desktop");
    reg.save(&path).unwrap();
    // The file holds only the hash, never the plaintext.
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.contains(&token), "注册表文件绝不能含 token 明文");
    assert!(text.contains(&rec.token_hash));
    let reg2 = ClientRegistry::<TestKind>::load(&path).unwrap();
    let id = reg2.authenticate(&token).expect("新 token 必须能认证");
    assert_eq!(id.name, "claude-desktop");
    assert_eq!(id.scopes, vec![Scope::Read]);
    assert!(reg2.authenticate("hatch_test_wrong").is_none());
    let mut reg3 = reg2;
    reg3.revoke("claude-desktop").unwrap();
    assert!(reg3.authenticate(&token).is_none());
    assert_eq!(reg3.active_count(), 0);
    reg3.save(&path).unwrap();
    let reg4 = ClientRegistry::<TestKind>::load(&path).unwrap();
    assert!(reg4.authenticate(&token).is_none());
    assert!(reg4.clients[0].revoked);
    let _ = fs::remove_file(&path);
}

#[test]
fn create_rejects_bad_and_duplicate_names() {
    let mut reg = ClientRegistry::<TestKind>::default();
    assert!(reg.create("", vec![Scope::Read]).is_err());
    assert!(reg.create("bad name!", vec![Scope::Read]).is_err());
    reg.create("a", vec![Scope::Read]).unwrap();
    assert!(reg.create("a", vec![Scope::Write]).is_err());
    assert!(reg.revoke("nope").is_err());
    reg.revoke("a").unwrap();
    assert!(reg.revoke("a").is_err()); // already revoked
}

#[test]
fn corrupt_registry_is_an_error_not_empty() {
    let path = tmp_path("corrupt");
    fs::write(&path, "{not json").unwrap();
    assert!(ClientRegistry::<TestKind>::load(&path).is_err());
    assert!(ClientRegistry::<TestKind>::load_if_present(&path).is_err());
    let _ = fs::remove_file(&path);
    assert!(ClientRegistry::<TestKind>::load_if_present(&path)
        .unwrap()
        .is_none());
}

#[test]
fn write_scope_token_authenticates_with_write_scope() {
    let mut reg = ClientRegistry::<TestKind>::default();
    let (_, token) = reg.create("w", vec![Scope::Write]).unwrap();
    let id = reg.authenticate(&token).unwrap();
    assert_eq!(id.scopes, vec![Scope::Write]);
    // Scope parsing is covered by the MCP scope tests (same type).
    assert_eq!(Scope::parse("read"), Ok(Scope::Read));
    assert!(Scope::parse("admin").is_err());
}
