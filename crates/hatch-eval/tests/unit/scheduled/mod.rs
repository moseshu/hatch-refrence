use super::*;

#[test]
fn bundled_world_loads() {
    let w = ScheduledWorld::load(&default_world_dir()).unwrap();
    assert!(ScheduledWorld::is_scheduled_world(&w.dir));
    assert_eq!(w.spec.jobs.len(), 3);
    assert_eq!(w.spec.checks.len(), 9);
    assert!(!ScheduledWorld::is_scheduled_world(
        &default_world_dir().join("../scheduler-basic")
    ));
}
