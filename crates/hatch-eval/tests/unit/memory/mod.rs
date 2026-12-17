use super::*;

#[test]
fn bundled_world_loads() {
    let w = MemoryWorld::load(&default_world_dir()).unwrap();
    assert!(MemoryWorld::is_memory_world(&w.dir));
    assert_eq!(w.spec.days.len(), 3);
    assert_eq!(w.spec.checks.len(), 8);
    assert!(w.spec.night_extract);
    assert!(!MemoryWorld::is_memory_world(
        &default_world_dir().join("../workspace-basic")
    ));
}

#[test]
fn pressure_world_fills_the_profile_and_names_its_targets() {
    let w = MemoryWorld::load(&pressure_world_dir()).unwrap();
    let tagged = w.spec.seed_claims.iter().filter(|c| !c.tags.is_empty()).count();
    assert!(tagged > 12, "the fixed profile must overflow: {tagged} tagged");
    assert!(w.spec.seed_claims.len() >= 30);
    assert_eq!(w.spec.targets.len(), 4);
    assert!(!w.spec.night_extract);
}
