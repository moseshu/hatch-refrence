use super::*;
use hatch_core::time::now;
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::ChatResponse;
use hatch_memory::{MemoryStore, NewClaim};
use hatch_scheduler::{Engine, JobStore, NewJob, RunStatus};
use std::sync::Arc;

const BODY1: &str = "{\"profile\":\"注重效率的工程师\",\"preferences\":[\"回复邮件用中文\"],\"ongoing\":[],\"facts\":[\"周三下午不安排会议\"]}";
const BODY2: &str = "{\"profile\":\"喜欢跑步的工程师\",\"preferences\":[],\"ongoing\":[\"准备周五的预算评审\"],\"facts\":[]}";

fn seed_db() -> Db {
    let db = Db::open_in_memory().unwrap();
    let t = now();
    let m = MemoryStore::new(&db);
    m.add(&NewClaim::stated("preference:reply", "回复邮件请用中文，语气简洁", "user:chat").with_salience(0.9), &t).unwrap();
    m.add(&NewClaim::stated("preference:meeting", "周三下午不安排会议", "user:chat").with_salience(0.5), &t).unwrap();
    db
}

fn worker_with(body: &str) -> (MemorySynthesisWorker, Arc<ScriptedModel>) {
    let model = Arc::new(ScriptedModel::ok("m", vec![ChatResponse::text(body)]));
    let m = model.clone();
    let factory: RouterFactory = Arc::new(move || Ok(hatch_llm::Router::single(m.clone())));
    (MemorySynthesisWorker { router: Some(factory) }, model)
}

#[test]
fn synthesizes_stores_and_overwrites_with_force() {
    let db = seed_db();
    let t = now();
    let (w1, _) = worker_with(BODY1);
    let r1 = w1.synthesize(&db, &t, &CancelToken::new(), false).unwrap();
    assert!(r1.generated && r1.source_claims == 2, "{r1:?}");
    let doc = load(&db).unwrap().unwrap();
    assert!(doc.content.contains("注重效率的工程师") && doc.content.contains("回复邮件用中文"));
    assert_eq!(doc.source_claims, 2);
    // Second run without --force is skipped by the recency guard.
    let r2 = w1.synthesize(&db, &t, &CancelToken::new(), false).unwrap();
    assert!(!r2.generated && r2.skipped_recent, "{r2:?}");
    // --force overwrites with the new body.
    let (w2, _) = worker_with(BODY2);
    let r3 = w2.synthesize(&db, &t, &CancelToken::new(), true).unwrap();
    assert!(r3.generated, "{r3:?}");
    let doc = load(&db).unwrap().unwrap();
    assert!(doc.content.contains("喜欢跑步的工程师") && doc.content.contains("准备周五的预算评审"));
    assert!(!doc.content.contains("注重效率的工程师"), "only the latest document is kept");
}

#[test]
fn stale_doc_bypasses_the_recency_guard() {
    let db = seed_db();
    let t = now();
    let (w1, _) = worker_with(BODY1);
    let r1 = w1.synthesize(&db, &t, &CancelToken::new(), false).unwrap();
    assert!(r1.generated, "{r1:?}");
    // A correction marks the just-written doc stale …
    let m = MemoryStore::new(&db);
    let old = m
        .current(&t)
        .unwrap()
        .into_iter()
        .find(|c| c.text.contains("回复邮件请用中文"))
        .unwrap()
        .id;
    m.correct(
        &old,
        &NewClaim::stated("preference:reply", "回复邮件请用英文", "user:cli"),
        &t,
    )
    .unwrap();
    assert!(load(&db).unwrap().unwrap().stale.is_some());
    // … so the next run regenerates even inside the 12-hour window.
    let (w2, _) = worker_with(BODY2);
    let r2 = w2.synthesize(&db, &t, &CancelToken::new(), false).unwrap();
    assert!(r2.generated && !r2.skipped_recent, "{r2:?}");
    assert!(load(&db).unwrap().unwrap().stale.is_none(), "a fresh synthesis clears the flag");
}

#[test]
fn model_failure_keeps_previous_doc() {
    let db = seed_db();
    let t = now();
    let (w1, _) = worker_with(BODY1);
    w1.synthesize(&db, &t, &CancelToken::new(), false).unwrap();
    let before = load(&db).unwrap().unwrap().content;
    let bad = Arc::new(ScriptedModel::ok("m", vec![ChatResponse::text("not json")]));
    let b = bad.clone();
    let factory: RouterFactory = Arc::new(move || Ok(hatch_llm::Router::single(b.clone())));
    let w2 = MemorySynthesisWorker { router: Some(factory) };
    let r = w2.synthesize(&db, &t, &CancelToken::new(), true).unwrap();
    assert!(!r.generated, "{r:?}");
    assert!(r.note.as_deref().unwrap_or("").contains("保留上一份"), "{r:?}");
    assert_eq!(load(&db).unwrap().unwrap().content, before, "failed run writes nothing");
}

#[test]
fn no_model_and_empty_memory_skip_gracefully() {
    let db = seed_db();
    let t = now();
    let w = MemorySynthesisWorker { router: None };
    let r = w.synthesize(&db, &t, &CancelToken::new(), false).unwrap();
    assert!(!r.generated);
    assert!(r.note.as_deref().unwrap_or("").contains("没有配置模型"));
    assert!(load(&db).unwrap().is_none(), "skipped run writes nothing");
    let empty = Db::open_in_memory().unwrap();
    let (w2, model) = worker_with(BODY1);
    let r2 = w2.synthesize(&empty, &t, &CancelToken::new(), false).unwrap();
    assert!(!r2.generated);
    assert!(r2.note.as_deref().unwrap_or("").contains("没有记忆可综合"));
    assert_eq!(model.requests().len(), 0, "no claims means no model call");
}

#[test]
fn scheduled_run_stores_the_document() {
    let db = seed_db();
    let t = now();
    let (w, _) = worker_with(BODY1);
    let e = Engine::new(&db, chrono_tz::Asia::Shanghai).register(KIND, Arc::new(w));
    JobStore::new(&db).add(&NewJob::new("synth", KIND, "daily 02:30"), &t, &chrono_tz::Asia::Shanghai).unwrap();
    let r = e.run_now("synth", &t, &CancelToken::new()).unwrap();
    assert_eq!(r.status, RunStatus::Ok, "{r:?}");
    assert!(load(&db).unwrap().unwrap().content.contains("注重效率的工程师"));
}
