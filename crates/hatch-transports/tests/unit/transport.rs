use super::*;
use crate::chats::ChatStore;
use crate::pipe::PipeTransport;
use crate::relay::RelayOutcome;

fn registry_with_pipe(dir: &Path) -> TransportRegistry {
    let mut reg = TransportRegistry::new();
    reg.register(Arc::new(PipeTransport::new(
        PipeDirs::default_under(dir),
        ChatStore::new(dir),
        dir.join("artifacts"),
        Arc::new(hatch_store::Db::open_in_memory().unwrap()),
    )));
    reg
}

#[test]
fn builtin_registers_only_pipe_and_names_the_real_channels() {
    let dir = tempfile::tempdir().unwrap();
    let reg = TransportRegistry::builtin(dir.path(), Arc::new(hatch_store::Db::open_in_memory().unwrap()));
    assert_eq!(reg.names(), vec!["pipe"]);
    assert!(reg.get("wechat").is_none(), "no real transport is registered");
    let missing = TransportRegistry::not_implemented();
    assert_eq!(missing.len(), 3);
    assert!(missing.iter().all(|s| !s.configured));
    assert!(missing.iter().any(|s| s.name == "wechat"));
    assert!(missing.iter().any(|s| s.name == "feishu"));
    assert!(missing.iter().any(|s| s.name == "telegram"));
    assert!(missing.iter().all(|s| s.guidance.contains("SECURITY.md")));
}

#[test]
fn registry_replaces_a_same_named_transport() {
    let dir = tempfile::tempdir().unwrap();
    let mut reg = registry_with_pipe(dir.path());
    reg.register(Arc::new(PipeTransport::new(
        PipeDirs::default_under(dir.path()),
        ChatStore::new(dir.path()),
        dir.path().join("artifacts"),
        Arc::new(hatch_store::Db::open_in_memory().unwrap()),
    )));
    assert_eq!(reg.names(), vec!["pipe"]);
    let _ = RelayOutcome::Blocked { reason: String::new() };
}

/// Nothing here can tell what an outside connector returned, so a chat that
/// forbids any category does not get a draft made from it.
#[test]
fn what_a_connector_returned_counts_as_every_restricted_category() {
    let labels = |name: &str| labels_for_tool_calls(&[name.to_string()]);
    for tool in ["mcp_post_read_mail", "connector_wiki_search"] {
        let found = labels(tool);
        for kind in [ContentKind::Mail, ContentKind::OtherPeople, ContentKind::Files] {
            assert!(found.contains(&kind), "{tool}: {found:?}");
        }
        assert!(!found.contains(&ContentKind::Secrets), "{tool}: {found:?}");
    }
    assert_eq!(labels("fs_read"), vec![ContentKind::Files]);
    assert!(labels("web_fetch").is_empty());
}
