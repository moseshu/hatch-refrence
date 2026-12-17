use super::*;

#[test]
fn bundled_world_loads_and_passes_in_pipeline_mode() {
    let w = SchedulerWorld::load(&default_world_dir()).unwrap();
    assert!(SchedulerWorld::is_scheduler_world(&w.dir));
    let r = run_scheduler_eval(&w, SchedMode::Pipeline).unwrap();
    let failed: Vec<_> = r.checks.iter().filter(|c| !c.passed).collect();
    assert!(failed.is_empty(), "{failed:#?}\n{}", r.render_markdown());
}
