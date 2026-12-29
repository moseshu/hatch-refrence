use super::*;
use chrono::Duration;
use hatch_core::time::parse_rfc3339;
use hatch_memory::NewClaim;

#[test]
fn process_memory_context_includes_recalled_preferences_beyond_profile_limit() {
    let db = Db::open_in_memory().unwrap();
    let mem = MemoryStore::new(&db);
    let now = parse_rfc3339("2026-11-25T00:00:00Z").unwrap();
    for minute in 1..=12 {
        let claim = NewClaim::stated(&format!("setting:{minute}"), "Use dark mode", "test")
            .with_tags(&["preference"]);
        mem.add(&claim, &(now - Duration::minutes(minute))).unwrap();
    }
    let target = NewClaim::stated("report:style", "Use a table for forecasts", "test")
        .with_tags(&["style"]);
    let id = mem.add(&target, &now).unwrap().id().to_string();

    let context = memory_context(&db, "Summarize forecasts", &now, crate::RecallMode::Auto);
    assert_eq!(context.len(), 13);
    assert!(context[12].starts_with(&format!("[{id}]")));
}
