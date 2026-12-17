use super::*;

#[test]
fn pipeline_passes_every_check() {
    let world = FaultsWorld::load(&super::super::default_world_dir()).unwrap();
    let r = run_faults_eval(&world, FtMode::Pipeline).unwrap();
    let md = r.render_markdown();
    assert_eq!(r.checks.len(), world.spec.checks.len(), "{md}");
    assert_eq!(r.passed(), r.checks.len(), "{md}");
    let injected = |id: &str| r.tasks.iter().find(|t| t.id == id).unwrap().faults_injected;
    assert_eq!(injected("transient-error"), 2, "{md}");
    assert_eq!(injected("lost-write-response"), 1, "{md}");
    assert!(injected("persistent-outage") >= 3, "{md}");
    assert_eq!(injected("paged-read"), 0, "{md}");
}
