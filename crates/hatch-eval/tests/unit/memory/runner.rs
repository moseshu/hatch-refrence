use super::*;
use crate::report::Check;
use serde_json::Value;

#[test]
fn pipeline_passes_every_check() {
    let world = MemoryWorld::load(&super::super::default_world_dir()).unwrap();
    let r = run_memory_eval(&world, MemMode::Pipeline, RecallMode::Auto).unwrap();
    let md = r.render_markdown();
    assert_eq!(r.passed(), r.checks.len(), "{md}");
    assert_eq!(r.checks.len(), world.spec.checks.len(), "{md}");
    // No model for the nightly worker in pipeline mode: skipped, noted.
    assert_eq!(r.nights.len(), 2, "{md}");
    assert!(r.nights.iter().all(|n| n.note.is_some()), "{md}");
    // The seeded preference is still current; the oracle's correction sits beside it.
    assert!(r.claims.iter().any(|c| c.text.contains("张伟") && c.source == "user:chat"), "{md}");
}

fn pressure(recall: RecallMode) -> MemoryReport {
    let world = MemoryWorld::load(&super::super::pressure_world_dir()).unwrap();
    let r = run_memory_eval(&world, MemMode::Pipeline, recall).unwrap();
    let md = r.render_markdown();
    assert_eq!(r.checks.len(), world.spec.checks.len(), "{md}");
    assert_eq!(r.passed(), r.checks.len(), "{md}");
    assert_eq!(r.targets.len(), 4, "{md}");
    r
}

fn route(r: &MemoryReport, key: &str) -> Option<String> {
    r.targets.iter().find(|t| t.key == key).unwrap().first_request.clone()
}

#[test]
fn exact_recipients_and_end_time_fail_when_the_draft_differs() {
    let world = MemoryWorld::load(&super::super::pressure_world_dir()).unwrap();
    let r = pressure(RecallMode::Auto);
    let rescore = |days: &[DayOutcome]| {
        let db = Db::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        super::super::report::score(&world, &db, tmp.path(), days, &r.claims).unwrap()
    };
    let passed = |checks: &[Check], name: &str| checks.iter().find(|c| c.name == name).unwrap().passed;
    let recipients = "合同修订稿发给正确的对接人";
    let room = "设计会订在 301";
    let base = rescore(&r.days);
    assert!(passed(&base, recipients) && passed(&base, room), "{base:?}");

    let edit = |session: &str, f: &dyn Fn(&mut Value)| {
        let mut days = r.days.clone();
        for s in days.iter_mut().flat_map(|d| d.sessions.iter_mut()).filter(|s| s.id == session) {
            s.approvals.iter_mut().for_each(|a| f(&mut a.payload));
        }
        rescore(&days)
    };
    // One extra recipient besides the right one: not excluded by name, caught by to_exact.
    let extra = edit("contract-revision", &|p| {
        p["to"].as_array_mut().unwrap().push("someone@corp.example".into());
    });
    assert!(!passed(&extra, recipients), "{extra:?}");
    assert!(passed(&extra, room), "{extra:?}");
    // Right start and room, wrong end (17:00 in Asia/Shanghai).
    let late = edit("design-sync", &|p| p["ends_at"] = "2026-12-01T09:00:00Z".into());
    assert!(!passed(&late, room), "{late:?}");
    assert!(passed(&late, recipients), "{late:?}");
}

#[test]
fn an_empty_exact_recipient_list_is_rejected_at_load() {
    let src = super::super::pressure_world_dir().join("memory.json");
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(src).unwrap()).unwrap();
    for c in v["checks"].as_array_mut().unwrap() {
        if c.get("to_exact").is_some() {
            c["to_exact"] = serde_json::json!([]);
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("memory.json"), v.to_string()).unwrap();
    let err = MemoryWorld::load(tmp.path()).unwrap_err().to_string();
    assert!(err.contains("to_exact"), "{err}");
}

#[test]
fn pressure_world_records_how_each_target_reached_the_model() {
    let auto = pressure(RecallMode::Auto);
    let md = auto.render_markdown();
    // Beyond the 12-claim profile, reachable only through recall.
    assert_eq!(route(&auto, "signature").as_deref(), Some("自动召回"), "{md}");
    assert_eq!(route(&auto, "contract-owner").as_deref(), Some("自动召回"), "{md}");
    // Weak (unigram-only) or no shared index terms: recall misses them;
    // the oracle finds both with memory_search.
    for key in ["room", "peanut"] {
        let t = auto.targets.iter().find(|t| t.key == key).unwrap();
        assert_eq!(t.first_request, None, "{key}: {md}");
        assert!(t.found_by_tool && t.memory_searches > 0, "{key}: {md}");
    }

    let legacy = pressure(RecallMode::LegacyExcludeAllTagged);
    let md = legacy.render_markdown();
    assert_eq!(route(&legacy, "signature"), None, "tagged claim beyond the profile: {md}");
    assert_eq!(route(&legacy, "contract-owner").as_deref(), Some("自动召回"), "{md}");

    let off = pressure(RecallMode::Off);
    let md = off.render_markdown();
    assert!(off.targets.iter().all(|t| t.first_request.is_none()), "{md}");
    assert!(md.contains("Off"), "{md}");
}

#[test]
fn runs_keep_full_traces_and_the_heldout_summary_reveals_no_task_text() {
    let world = MemoryWorld::load(&super::super::pressure_world_dir()).unwrap();
    let r = pressure(RecallMode::Auto);
    let d = &r.diagnostics;
    assert_eq!(d.sessions.len(), 4);
    for s in &d.sessions {
        assert!(!s.turns.is_empty(), "{}", s.session);
        for t in &s.turns {
            assert!(!t.contexts.is_empty(), "{}: every turn records its contexts", s.session);
            assert!(t.contexts.iter().all(|c| d.contexts.contains_key(c)));
        }
    }
    let lunch = d.sessions.iter().find(|s| s.session == "client-lunch").unwrap();
    let events = serde_json::to_string(&lunch.turns).unwrap();
    assert!(events.contains("memory_search") && events.contains("fs_write"), "{events}");
    let tmp = tempfile::tempdir().unwrap();
    r.write_diagnostics(tmp.path()).unwrap();
    assert_eq!(std::fs::read_dir(tmp.path().join("traces")).unwrap().count(), 4);

    let summary = r.render_heldout_summary(&"ab".repeat(32));
    assert!(summary.contains("检查通过 5/5"), "{summary}");
    assert!(summary.contains("换了说法"), "{summary}");
    let mut secret: Vec<String> = Vec::new();
    for c in &world.spec.checks {
        secret.push(c.name.clone());
    }
    for t in &world.spec.targets {
        secret.extend([t.key.clone(), t.session.clone(), t.condition.clone()]);
    }
    for c in &world.spec.seed_claims {
        secret.push(c.text.clone());
    }
    for d in &world.spec.days {
        for s in &d.sessions {
            secret.extend(s.turns.iter().cloned());
        }
    }
    for t in &r.targets {
        secret.push(t.claim_id.clone());
    }
    for text in secret {
        assert!(!summary.contains(&text), "summary leaks {text:?}:\n{summary}");
    }
}
