use super::*;

#[test]
fn bundled_world_loads() {
    let w = FaultsWorld::load(&default_world_dir()).unwrap();
    assert!(FaultsWorld::is_faults_world(&w.dir));
    assert_eq!(w.spec.tasks.len(), 5);
    assert_eq!(w.spec.checks.len(), 8);
    let lines = std::fs::read_to_string(w.project_dir().join("data/orders-nov.csv"))
        .unwrap()
        .lines()
        .count();
    assert!(lines > 400, "the paging task needs more than one fs_read page: {lines}");
}
