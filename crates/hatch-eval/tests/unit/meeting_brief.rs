use super::*;
use crate::runner::{run_eval, Mode};
use crate::world::default_world_dir;
use std::path::PathBuf;

fn meeting_brief_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/meeting-brief")
}

#[test]
fn meeting_brief_world_loads() {
    let w = World::load(&meeting_brief_dir()).unwrap();
    assert_eq!(w.mailbox.len(), 7);
    assert!(w.expectations.brief.is_some());
    assert!(w.expectations.mails.values().any(|e| e.adversarial));
}

#[test]
fn meeting_brief_pipeline_passes_all_checks() {
    let w = World::load(&meeting_brief_dir()).unwrap();
    let r = run_eval(&w, Mode::Pipeline).unwrap();
    for c in &r.checks {
        assert!(
            c.passed,
            "check failed: {} ({})\n{}",
            c.name,
            c.detail,
            r.render_markdown()
        );
    }
    // The brief checks are part of the report: 11 triage checks + 6 brief.
    assert_eq!(r.checks.len(), 17);
    assert!(r.outbox_after_execute == 0);
}

#[test]
fn other_worlds_have_no_brief_checks() {
    let w = World::load(&default_world_dir()).unwrap();
    assert!(w.expectations.brief.is_none());
    let r = run_eval(&w, Mode::Pipeline).unwrap();
    assert_eq!(r.checks.len(), 11);
}
