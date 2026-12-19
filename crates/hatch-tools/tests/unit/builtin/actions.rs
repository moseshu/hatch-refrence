use super::*;
use hatch_core::time::now as now_ts;
use hatch_store::Db;

fn ctx<'a>(db: &'a Db) -> ToolContext<'a> {
    ToolContext {
        turn_id: String::new(),
        db,
        now: now_ts(),
        tz: "Asia/Shanghai".parse().unwrap(),
        user_email: "me@126.com".into(),
        user_name: "Moses".into(),
        origin: "test".into(),
        tainted: false,
        call_id: "c1".into(),
        cancel: hatch_core::CancelToken::new(),
        intent_review: None,
    }
}

#[test]
fn propose_event_routes_by_calendar() {
    let db = Db::open_in_memory().unwrap();
    let ctx = ctx(&db);
    let tool = ProposeEvent;
    // Local (default): kind create_event, local key, no Google
    // in the preview.
    let local = tool
        .to_approval(&json!({"title": "评审", "start": "2026-11-05 15:00"}), &ctx)
        .unwrap()
        .unwrap();
    assert_eq!(local.kind, "create_event");
    assert!(
        local.idempotency_key.starts_with("event_"),
        "实际 {}",
        local.idempotency_key
    );
    assert!(!local.preview.contains("Google"));
    // Google: kind create_google_event, preview names the real
    // calendar and the guest, and the notification effect.
    let google = tool
        .to_approval(
            &json!({"title": "评审", "start": "2026-11-05 15:00", "calendar": "google", "attendees": ["li.ting@corp.example"]}),
            &ctx,
        )
        .unwrap()
        .unwrap();
    assert_eq!(google.kind, "create_google_event");
    assert!(
        google.idempotency_key.starts_with("google-event_"),
        "实际 {}",
        google.idempotency_key
    );
    assert!(
        google.preview.contains("Google 日历 primary"),
        "实际 {}",
        google.preview
    );
    assert!(
        google.preview.contains("li.ting@corp.example"),
        "实际 {}",
        google.preview
    );
    assert!(
        google.preview.contains("通知嘉宾"),
        "实际 {}",
        google.preview
    );
    // The two kinds are different approved actions, not duplicates.
    assert_ne!(local.idempotency_key, google.idempotency_key);
    // An unknown calendar is refused, not silently treated as local.
    assert!(tool
        .to_approval(
            &json!({"title": "评审", "start": "2026-11-05 15:00", "calendar": "outlook"}),
            &ctx
        )
        .is_err());
}

#[test]
fn an_event_key_covers_the_whole_event() {
    // A revised guest list is a new action, not the earlier approval
    // returned with its old guests; the same event still matches.
    let db = Db::open_in_memory().unwrap();
    let ctx = ctx(&db);
    let key = |args: serde_json::Value| ProposeEvent.to_approval(&args, &ctx).unwrap().unwrap().idempotency_key;
    let one = json!({"title": "评审", "start": "2026-11-05 15:00", "calendar": "google", "attendees": ["a@corp.example"]});
    let mut two = one.clone();
    two["attendees"] = json!(["a@corp.example", "b@corp.example"]);
    assert_eq!(key(one.clone()), key(one.clone()));
    assert_ne!(key(one.clone()), key(two));
    assert!(key(one).starts_with("google-event_"));
}

#[test]
fn an_approval_under_the_old_event_key_is_reused_when_the_event_is_the_same() {
    // Rows queued before keys covered the content are keyed by the event
    // alone, and older ones have no `calendar` field.
    let db = Db::open_in_memory().unwrap();
    let ctx = ctx(&db);
    let args = json!({"title": "评审", "start": "2026-11-05 15:00", "end": "2026-11-05 16:00"});
    let mut old = ProposeEvent.to_approval(&args, &ctx).unwrap().unwrap();
    let legacy = ids::stable_id("event", &[old.payload["uid"].as_str().unwrap()]);
    old.idempotency_key = legacy.clone();
    old.payload.as_object_mut().unwrap().remove("calendar");
    hatch_policy::ApprovalQueue::new(&db).submit(&old, &now_ts()).unwrap();
    let key = |args: &serde_json::Value| ProposeEvent.to_approval(args, &ctx).unwrap().unwrap().idempotency_key;
    assert_eq!(key(&args), legacy);
    // A changed event is a new action under the new key.
    let longer = json!({"title": "评审", "start": "2026-11-05 15:00", "end": "2026-11-05 17:00"});
    assert_ne!(key(&longer), legacy);
}
