use super::*;
use chrono::Duration;
use hatch_policy::{ActionClass, NewApproval};
use serde_json::{json, Value};

const TURN: &str = "turn_now";

fn now() -> Timestamp {
    parse_rfc3339("2026-12-19T10:00:00+08:00").unwrap()
}

/// Queues an approval of `kind` for `turn` with `payload`, returning its id.
fn queue_in(db: &Db, turn: &str, key: &str, kind: &str, payload: Value) -> String {
    ApprovalQueue::new(db)
        .submit(
            &NewApproval {
                turn_id: turn.into(),
                idempotency_key: key.into(),
                kind: kind.into(),
                class: ActionClass::WriteCalendar,
                title: format!("新建日程：{key}"),
                preview: key.into(),
                payload,
                reasons: vec![],
                origin: "chat:t".into(),
                ttl: Duration::hours(1),
            },
            &now(),
        )
        .unwrap()
        .id()
        .to_string()
}

fn event(title: &str, start: &str, guests: &[&str]) -> Value {
    json!({"title": title, "starts_at": start, "attendees": guests})
}

/// An event proposal this turn.
fn queue(db: &Db, key: &str, kind: &str, title: &str, start: &str) -> String {
    queue_in(db, TURN, key, kind, event(title, start, &[]))
}

fn status(db: &Db, id: &str) -> ApprovalStatus {
    ApprovalQueue::new(db).get(id).unwrap().status
}

fn get(db: &Db, id: &str) -> Approval {
    ApprovalQueue::new(db).get(id).unwrap()
}

const NINE: &str = "2026-12-28T02:00:00Z";

#[test]
fn a_revision_of_the_same_meeting_replaces_the_pending_one() {
    // The live case: local first, then Google with the invitee.
    let db = Db::open_in_memory().unwrap();
    let local = queue(&db, "local", "create_event", "与 Dana 做季度回顾", NINE);
    let google = queue_in(
        &db,
        TURN,
        "google",
        "create_google_event",
        event("季度回顾", NINE, &["dana@corp.example"]),
    );
    let done = supersede(&db, TURN, std::slice::from_ref(&local), std::slice::from_ref(&google), &now())
        .expect("the earlier proposal is replaced");
    assert_eq!(done.replaced, vec![local.clone()]);
    assert!(done.note.contains(&local) && done.note.contains(&google), "{}", done.note);
    assert_eq!(status(&db, &local), ApprovalStatus::Invalidated);
    assert_eq!(get(&db, &local).superseded_by(), Some(google.as_str()));
    assert_eq!(status(&db, &google), ApprovalStatus::Pending);
}

#[test]
fn the_same_instant_in_another_offset_and_spacing_is_the_same_meeting() {
    let db = Db::open_in_memory().unwrap();
    let first = queue(&db, "a", "create_event", "Sync with Dana", NINE);
    let second = queue(&db, "b", "create_event", "sync  with dana!", "2026-12-28T10:00:00+08:00");
    assert!(supersede(&db, TURN, &[first.clone()], &[second], &now()).is_some());
    assert_eq!(status(&db, &first), ApprovalStatus::Invalidated);
}

#[test]
fn different_events_at_the_same_hour_are_both_kept() {
    let db = Db::open_in_memory().unwrap();
    let release = queue(&db, "release", "create_event", "项目发版", NINE);
    let water = queue(&db, "water", "create_event", "停水提醒", NINE);
    assert_eq!(supersede(&db, TURN, &[release.clone()], &[water], &now()), None);
    assert_eq!(status(&db, &release), ApprovalStatus::Pending);
}

#[test]
fn the_same_title_with_other_guests_is_another_meeting() {
    let db = Db::open_in_memory().unwrap();
    let a = queue_in(&db, TURN, "a", "create_google_event", event("1:1", NINE, &["a@corp.example"]));
    let b = queue_in(&db, TURN, "b", "create_google_event", event("1:1", NINE, &["b@corp.example"]));
    assert_eq!(supersede(&db, TURN, &[a.clone()], &[b], &now()), None);
    assert_eq!(status(&db, &a), ApprovalStatus::Pending);
    // Adding a guest to the same meeting is a revision.
    let c = queue_in(
        &db,
        TURN,
        "c",
        "create_google_event",
        event("1:1", NINE, &["a@corp.example", "c@corp.example"]),
    );
    assert!(supersede(&db, TURN, &[a.clone()], &[c], &now()).is_some());
}

#[test]
fn other_starts_and_other_kinds_are_left_alone() {
    let db = Db::open_in_memory().unwrap();
    let monday = queue(&db, "monday", "create_event", "评审", "2026-12-21T02:00:00Z");
    let mail = queue_in(&db, TURN, "mail", "send_email", event("评审", NINE, &[]));
    let new = queue(&db, "new", "create_event", "评审", NINE);
    assert_eq!(supersede(&db, TURN, &[monday.clone(), mail.clone()], &[new], &now()), None);
    assert_eq!(status(&db, &monday), ApprovalStatus::Pending);
    assert_eq!(status(&db, &mail), ApprovalStatus::Pending);
}

#[test]
fn an_approval_from_another_turn_is_never_replaced() {
    // An identical proposal returns the earlier turn's approval: neither
    // it nor anything it meets this turn is a revision of this turn's.
    let db = Db::open_in_memory().unwrap();
    let earlier = queue_in(&db, "turn_before", "earlier", "create_event", event("项目发版", NINE, &[]));
    let new = queue(&db, "new", "create_event", "项目发版", NINE);
    assert_eq!(supersede(&db, TURN, &[earlier.clone()], &[new.clone()], &now()), None);
    assert_eq!(status(&db, &earlier), ApprovalStatus::Pending);
    let mine = queue(&db, "mine", "create_event", "项目发版", NINE);
    assert_eq!(supersede(&db, TURN, &[mine.clone()], &[earlier], &now()), None);
    assert_eq!(status(&db, &mine), ApprovalStatus::Pending);
}

#[test]
fn a_decided_proposal_is_never_replaced() {
    let db = Db::open_in_memory().unwrap();
    let approved = queue(&db, "approved", "create_event", "评审", NINE);
    ApprovalQueue::new(&db).decide(&approved, true, "ok", &now()).unwrap();
    let new = queue(&db, "new", "create_event", "评审", NINE);
    assert_eq!(supersede(&db, TURN, &[approved.clone()], &[new], &now()), None);
    assert_eq!(status(&db, &approved), ApprovalStatus::Approved);
}

#[test]
fn a_rejected_new_proposal_replaces_nothing() {
    let db = Db::open_in_memory().unwrap();
    let first = queue(&db, "first", "create_event", "评审", NINE);
    let second = queue(&db, "second", "create_event", "评审", NINE);
    ApprovalQueue::new(&db).decide(&second, false, "no", &now()).unwrap();
    assert_eq!(supersede(&db, TURN, &[first.clone()], &[second], &now()), None);
    assert_eq!(status(&db, &first), ApprovalStatus::Pending);
}

#[test]
fn the_same_proposal_resubmitted_is_not_its_own_replacement() {
    let db = Db::open_in_memory().unwrap();
    let id = queue(&db, "same", "create_event", "评审", NINE);
    assert_eq!(supersede(&db, TURN, &[id.clone()], &[id.clone()], &now()), None);
    assert_eq!(status(&db, &id), ApprovalStatus::Pending);
}

#[test]
fn a_title_inside_another_is_a_different_event_unless_the_rest_names_a_guest() {
    let db = Db::open_in_memory().unwrap();
    // "发布会直播提醒" is its own reminder, not a revised "发布会".
    let launch = queue(&db, "launch", "create_event", "发布会", NINE);
    let reminder = queue(&db, "reminder", "create_event", "发布会直播提醒", NINE);
    assert_eq!(supersede(&db, TURN, &[launch.clone()], &[reminder], &now()), None);
    let weekly = queue(&db, "weekly", "create_event", "周会", NINE);
    let product = queue(&db, "product", "create_event", "产品周会", NINE);
    assert_eq!(supersede(&db, TURN, &[weekly.clone()], &[product], &now()), None);
    assert_eq!(status(&db, &launch), ApprovalStatus::Pending);
    assert_eq!(status(&db, &weekly), ApprovalStatus::Pending);
    // The extra words name the invited guest: the same meeting.
    let short = queue(&db, "short", "create_event", "Sync", NINE);
    let named = queue_in(&db, TURN, "named", "create_google_event", event("Sync with Dana", NINE, &["dana@corp.example"]));
    assert!(supersede(&db, TURN, &[short.clone()], &[named], &now()).is_some());
    assert_eq!(status(&db, &short), ApprovalStatus::Invalidated);
}
