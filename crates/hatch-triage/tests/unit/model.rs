use super::*;
use serde_json::json;

#[test]
fn valid_and_invalid() {
    let v = json!({"category": "Reply", "priority": "high", "summary": "约周三开会", "needs_reply": true,
        "reply_hint": "确认时间", "events": [{"title": "评审", "start": "2026-11-04T15:00:00+08:00", "end": "", "is_request": true},
        {"title": "bad", "start": "明天"}], "suspicious": false});
    let r = from_model_json("m1", &v, "x").unwrap();
    assert_eq!(r.category, Category::Reply);
    assert_eq!(r.events.len(), 1);
    assert!(r.events[0].end.is_none());
    assert!(from_model_json(
        "m1",
        &json!({"category": "weird", "priority": "high", "needs_reply": true}),
        "x"
    )
    .is_err());
    assert!(from_model_json(
        "m1",
        &json!({"category": "fyi", "priority": "high", "needs_reply": "yes"}),
        "x"
    )
    .is_err());
    assert!(from_model_json(
        "m1",
        &json!({"category": "unclassified", "priority": "low", "needs_reply": false}),
        "x"
    )
    .is_err());
    assert!(Category::Spam.never_reply());
}
