use super::*;

#[test]
fn bundled_world_loads() {
    let w = DelegateWorld::load(&default_world_dir()).unwrap();
    assert!(DelegateWorld::is_delegate_world(&w.dir));
    assert_eq!(w.spec.max_depth, 1);
    assert_eq!(w.spec.grants[0].pattern, "sh slow.sh");
    assert!(!DelegateWorld::is_delegate_world(
        &default_world_dir().join("../workspace-basic")
    ));
}
