use super::*;

#[test]
fn missing_capability_reply_names_the_enable_path() {
    let m = CapabilityManifest::local_default();
    assert!(m.supports("file_access"));
    assert!(!m.supports("computer.control"));
    let reply = missing_reply(&m, "computer.control");
    assert!(reply.contains("不支持 computer.control"), "{reply}");
    assert!(reply.contains("做不了"), "{reply}");
    assert!(reply.contains("辅助功能"), "{reply}");
    // Unknown capability: still honest, still no pretence.
    let reply = missing_reply(&m, "teleport");
    assert!(reply.contains("不支持 teleport") && reply.contains("没有已知的开通路径"), "{reply}");
}

#[test]
fn manifest_round_trips_and_unknown_device_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let store = CapabilityStore::new(dir.path());
    assert!(store.load("macbook").is_err(), "unknown device must not be treated as capable");
    let m = store.local().unwrap();
    assert!(store.manifest_path("local").is_file(), "default manifest is written for the user to edit");
    let back = store.load("local").unwrap();
    assert_eq!(back, m);
    assert_eq!(store.list_devices().unwrap(), vec!["local"]);
}
