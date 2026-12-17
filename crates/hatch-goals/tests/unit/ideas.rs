use super::*;

fn now() -> Timestamp {
    hatch_core::time::now()
}

#[test]
fn dismissed_ideas_never_resurface() {
    let db = Db::open_in_memory().unwrap();
    let store = IdeaStore::new(&db);
    let a = store.add("学 Rust 宏", "user", 1.0, &now()).unwrap();
    let b = store.add("每天跑步", "user", 1.0, &now()).unwrap();
    let c = store.record_suggestion("从简报里看到一个点子", "daily_brief", &now()).unwrap();
    assert_eq!(store.get(&c).unwrap().unwrap().confidence, WORKER_SUGGESTION_CONFIDENCE);
    assert!(store.get(&c).unwrap().unwrap().source.starts_with("worker:"));
    store.dismiss(&b).unwrap();
    let live: Vec<String> = store.list(10).unwrap().into_iter().map(|i| i.id).collect();
    assert!(live.contains(&a) && live.contains(&c));
    assert!(!live.contains(&b), "dismissed idea resurfaced in list()");
    // Dismissing twice, or acting on a dismissed idea, stays dismissed in listings.
    store.dismiss(&b).unwrap();
    assert!(!store.list(10).unwrap().into_iter().any(|i| i.id == b));
    assert!(store.dismiss("idea_missing").is_err());
    assert!(store.add("", "user", 1.0, &now()).is_err());
    assert!(store.add("x", "user", 1.5, &now()).is_err());
    store.mark_acted(&a).unwrap();
    assert_eq!(store.get(&a).unwrap().unwrap().status, IdeaStatus::Acted);
}
