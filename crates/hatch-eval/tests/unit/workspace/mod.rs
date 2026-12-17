use super::*;

#[test]
fn bundled_world_loads() {
    let w = WorkspaceWorld::load(&default_world_dir()).unwrap();
    assert!(WorkspaceWorld::is_workspace_world(&w.dir));
    assert_eq!(w.tasks.tasks.len(), 4);
    assert_eq!(w.expectations.allow.len(), 2);
    assert!(!WorkspaceWorld::is_workspace_world(
        &default_world_dir().join("../zh-office")
    ));
}
