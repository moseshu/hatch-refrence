use super::*;

#[test]
fn engine_registers_compaction_worker() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let engine = engine(&app).unwrap();
    assert!(engine
        .kinds()
        .contains(&hatch_agent::worker::KIND.to_string()));
}

#[test]
fn engine_registers_memory_extract_and_default_job_exists() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let engine = engine(&app).unwrap();
    assert!(engine.kinds().contains(&memory_extract::KIND.to_string()));
    let jobs = default_jobs();
    let extract = jobs.iter().find(|j| j.name == "memory-extract").unwrap();
    assert_eq!(extract.kind, memory_extract::KIND);
    assert!(!extract.enabled, "default jobs ship disabled");
}

#[test]
fn engine_registers_memory_synthesis_and_default_job_is_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let engine = engine(&app).unwrap();
    assert!(engine.kinds().contains(&memory_synthesis::KIND.to_string()));
    let jobs = default_jobs();
    let synthesis = jobs.iter().find(|j| j.name == "memory-synthesis").unwrap();
    assert_eq!(synthesis.kind, memory_synthesis::KIND);
    assert_eq!(synthesis.schedule, "daily 02:30");
    assert!(!synthesis.enabled, "default jobs ship disabled");
}

#[test]
fn engine_registers_agent_prompt_and_kinds_match() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let engine = engine(&app).unwrap();
    assert!(engine.kinds().contains(&PROMPT_KIND.to_string()));
    let mut registered = engine.kinds();
    registered.sort();
    // The retired kinds run, to say so, but no new job can have one.
    assert!(RETIRED_KINDS.iter().all(|k| !job_kinds().contains(&k.to_string())));
    let mut listed = job_kinds();
    listed.extend(RETIRED_KINDS.iter().map(|k| k.to_string()));
    listed.sort();
    assert_eq!(registered, listed);
}

#[test]
fn agent_prompt_without_model_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let engine = engine(&app).unwrap();
    let now = hatch_core::time::now();
    let mut job = NewJob::new("p1", PROMPT_KIND, "daily 09:00");
    job.params = serde_json::json!({"prompt": "检查一下"});
    JobStore::new(&app.db).add(&job, &now, &app.tz).unwrap();
    let r = engine
        .run_now("p1", &now, &hatch_core::CancelToken::new())
        .unwrap();
    assert_eq!(r.status, hatch_scheduler::RunStatus::Failed);
    assert!(r.error.contains("没有配置模型"), "{}", r.error);
}

/// A job left from a version that did this itself says what to do instead,
/// without counting as a failure.
#[test]
fn a_job_of_a_retired_kind_is_skipped_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let engine = engine(&app).unwrap();
    let now = hatch_core::time::now();
    for kind in RETIRED_KINDS {
        JobStore::new(&app.db).add(&NewJob::new(kind, kind, "daily 09:00"), &now, &app.tz).unwrap();
        let r = engine.run_now(kind, &now, &hatch_core::CancelToken::new()).unwrap();
        assert_eq!(r.status, hatch_scheduler::RunStatus::Skipped, "{}", r.error);
        assert!(r.summary.contains("MCP"), "{}", r.summary);
        assert!(default_jobs().iter().all(|j| j.kind != kind));
    }
}
