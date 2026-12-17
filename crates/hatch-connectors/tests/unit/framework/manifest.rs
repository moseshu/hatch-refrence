use super::*;

fn manifest_toml() -> &'static str {
    r#"
        name = "notes"
        command = "hatch-notes-connector"
        timeout_secs = 10
        connect_guidance = "Set HATCH_NOTES_DIR."

        [[ops]]
        name = "list_notes"
        description = "List notes."
        read_only = true

        [[ops]]
        name = "write_note"
        description = "Write a note."
        read_only = false
        "#
}

#[test]
fn parse_valid_manifest() {
    let m = ConnectorManifest::parse(manifest_toml()).unwrap();
    assert_eq!(m.name, "notes");
    assert_eq!(m.ops.len(), 2);
    assert!(m.op("list_notes").unwrap().read_only);
    assert!(!m.op("write_note").unwrap().read_only);
    assert_eq!(m.token_env, "CONNECTOR_TOKEN");
    assert_eq!(m.timeout().as_secs(), 10);
}

#[test]
fn parse_rejects_empty_ops() {
    let err = ConnectorManifest::parse("name = \"x\"\ncommand = \"y\"\n").unwrap_err();
    assert!(matches!(err, Error::Config(_)));
}

#[test]
fn parse_rejects_duplicate_op() {
    let text = "name = \"x\"\ncommand = \"y\"\n[[ops]]\nname = \"a\"\n[[ops]]\nname = \"a\"\n";
    assert!(ConnectorManifest::parse(text).is_err());
}

#[test]
fn parse_rejects_bad_name() {
    let text = "name = \"has space\"\ncommand = \"y\"\n[[ops]]\nname = \"a\"\n";
    assert!(ConnectorManifest::parse(text).is_err());
}

#[test]
fn parse_rejects_bad_token_ref() {
    let text = "name = \"x\"\ncommand = \"y\"\ntoken_ref = \"has space\"\n[[ops]]\nname = \"a\"\n";
    assert!(ConnectorManifest::parse(text).is_err());
}

#[test]
fn default_timeout_is_30s() {
    let mut m = ConnectorManifest::parse(manifest_toml()).unwrap();
    m.timeout_secs = 0;
    assert_eq!(m.timeout().as_secs(), 30);
}
