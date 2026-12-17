use super::*;
use hatch_core::time::now;
use hatch_memory::NewClaim;
use hatch_scheduler::{Engine, JobStore, NewJob, RunStatus};
use hatch_store::Db;
use std::sync::Arc;

#[test]
fn merges_only_near_identical_proposes_the_rest_and_deletes_nothing() {
    let db = Db::open_in_memory().unwrap();
    let m = MemoryStore::new(&db);
    let t = now();
    let a = m
        .add(
            &NewClaim::stated(
                "preference:reply",
                "回复邮件请用中文，语气简洁",
                "user:chat",
            ),
            &t,
        )
        .unwrap()
        .id()
        .to_string();
    let b = m
        .add(
            &NewClaim::stated(
                "preference:reply",
                "回复邮件请用中文，语气简洁。",
                "user:chat",
            ),
            &t,
        )
        .unwrap()
        .id()
        .to_string();
    let c = m
        .add(
            &NewClaim::stated("preference:meeting", "周三下午不安排会议", "user:chat"),
            &t,
        )
        .unwrap()
        .id()
        .to_string();
    let d = m
        .add(
            &NewClaim::stated("preference:meeting", "周三下午尽量不安排会议", "user:chat"),
            &t,
        )
        .unwrap()
        .id()
        .to_string();
    let total_before = db.count("claims").unwrap();
    let tz = chrono_tz::Asia::Shanghai;
    let w = MemoryFlushWorker {
        router: None,
        attention: AttentionPolicy {
            tz,
            ..Default::default()
        },
    };
    let e = Engine::new(&db, tz).register(KIND, Arc::new(w));
    JobStore::new(&db)
        .add(&NewJob::new("flush", KIND, "daily 03:15"), &t, &tz)
        .unwrap();
    let r = e.run_now("flush", &t, &CancelToken::new()).unwrap();
    assert_eq!(r.status, RunStatus::Ok, "{r:?}");
    assert_eq!(db.count("claims").unwrap(), total_before, "nothing deleted");
    // Punctuation-only difference: the older claim is linked to the newer one.
    assert_eq!(
        m.get(&a).unwrap().unwrap().replaced_by.as_deref(),
        Some(b.as_str())
    );
    // The meeting pair differs in meaning ("尽量"): proposed, untouched.
    assert!(m.get(&c).unwrap().unwrap().replaced_by.is_none());
    assert!(m.get(&d).unwrap().unwrap().replaced_by.is_none());
    let out = crate::WorkerOutputs::new(&db).unread().unwrap();
    assert!(
        out[0].content.contains("待你决定") && out[0].content.contains("尽量"),
        "{}",
        out[0].content
    );
}
