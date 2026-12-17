use hatch_mcp::load_server_config;

/// Self-signed `CN=localhost` cert + key, generated only for tests
/// (`openssl req -x509 -newkey rsa:2048 -nodes -subj /CN=localhost`).
/// Never used outside tests.
const TEST_CERT_PEM: &str = include_str!("fixtures/test-cert.pem");
const TEST_KEY_PEM: &str = include_str!("fixtures/test-key.pem");

fn write_fixture(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    std::fs::write(&cert, TEST_CERT_PEM).unwrap();
    std::fs::write(&key, TEST_KEY_PEM).unwrap();
    (cert, key)
}

#[test]
fn loads_matching_cert_and_key() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_fixture(dir.path());
    assert!(load_server_config(&cert, &key).is_ok());
}

#[test]
fn missing_files_and_mismatched_key_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = write_fixture(dir.path());
    assert!(load_server_config(&dir.path().join("nope.pem"), &key).is_err());
    assert!(load_server_config(&cert, &dir.path().join("nope.pem")).is_err());
    // A different, valid key does not match the certificate.
    let other_key = dir.path().join("other-key.pem");
    std::fs::write(
        &other_key,
        include_str!("fixtures/test-other-key.pem"),
    )
    .unwrap();
    assert!(load_server_config(&cert, &other_key).is_err());
    // Garbage PEM is an error, not a panic.
    let bad = dir.path().join("bad.pem");
    std::fs::write(&bad, "not a pem file at all").unwrap();
    assert!(load_server_config(&bad, &key).is_err());
}
