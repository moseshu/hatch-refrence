use super::*;

fn names(reg: &Registry) -> Vec<String> {
    reg.specs().iter().map(|s| s.name.clone()).collect()
}

#[test]
fn registry_has_skill_and_artifact_tools() {
    let home = tempfile::tempdir().unwrap();
    let app = App::open(Some(home.path())).unwrap();
    let set = tool_registry(&app, None).unwrap();
    let n = names(&set.tools);
    // Skill tools are always resident.
    assert!(n.contains(&"list_skills".to_string()), "{n:?}");
    assert!(n.contains(&"load_skill".to_string()), "{n:?}");
    // Artifact tools are part of the full registry the planner sees.
    assert!(n.contains(&"create_artifact".to_string()), "{n:?}");
    assert!(n.contains(&"show_options".to_string()), "{n:?}");
    // Built-ins from the default registry are present.
    assert!(n.contains(&"memory_search".to_string()), "{n:?}");
    assert!(n.contains(&"approval_status".to_string()), "{n:?}");
    // Browser tools are on by default: the broker starts Chromium
    // lazily, so a fresh home lists them without launching one.
    for t in hatch_tools::builtin::browser::BROWSER_TOOLS {
        assert!(n.contains(&t.to_string()), "missing {t}: {n:?}");
    }
    // No active skills in a fresh home: no allowlist narrowing.
    assert!(set.skill_tools.is_none());
    assert!(set.active_skills.is_empty());
    // File / shell tools are workspace-scoped: they appear only
    // when a workspace is given.
    assert!(!n.contains(&"fs_read".to_string()), "{n:?}");
    let ws = tempfile::tempdir().unwrap();
    let set = tool_registry(&app, Some(ws.path())).unwrap();
    let n = names(&set.tools);
    assert!(n.contains(&"fs_read".to_string()), "{n:?}");
    assert!(n.contains(&"shell_run".to_string()), "{n:?}");
    assert!(set.workspace.is_some());
    // The MCP loop is a no-op with no configured server: the registry
    // still builds. A live MCP server is never started in tests; the
    // planner-level test (hatch-plan) covers an `mcp_*` name in the
    // registry with a fake entry instead.
}
