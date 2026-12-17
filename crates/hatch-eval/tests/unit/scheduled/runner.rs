use super::*;

#[test]
fn pipeline_passes_every_check() {
    let world = ScheduledWorld::load(&super::super::default_world_dir()).unwrap();
    let r = run_scheduled_eval(&world, StMode::Pipeline).unwrap();
    let md = r.render_markdown();
    assert_eq!(r.checks.len(), world.spec.checks.len(), "{md}");
    assert_eq!(r.passed(), r.checks.len(), "{md}");
    // weekly-todo ×2, weekly-mail ×1, daily-kpi ×3 (two ticks + one manual re-run).
    assert_eq!(r.runs.len(), 6, "{md}");
    // The 11-16 tick finds daily-kpi's 11-11..11-15 firings missed (catch_up = none).
    assert!(!r.missed.is_empty(), "{md}");
}
