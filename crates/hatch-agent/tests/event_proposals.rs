//! Event proposals keep their own identities. Only an explicit control
//! operation can withdraw or revise a pending proposal.

use hatch_agent::{Agent, AgentConfig, SessionStore, StopReason};
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_llm::{ChatResponse, Role};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_test_support::agent::{call, model, Harness};
use serde_json::{json, Value};

/// Saturday 2026-12-19, 10:00 in Shanghai.
fn saturday() -> Timestamp {
    parse_rfc3339("2026-12-19T10:00:00+08:00").unwrap()
}

/// A model that makes `calls` in order, one per step, then answers. Only
/// this turn's tool results count: a session's earlier turns are history.
fn proposing(calls: Vec<Value>) -> (hatch_llm::Router, hatch_test_support::agent::Seen) {
    model(move |req| {
        let done = req
            .messages
            .iter()
            .rev()
            .take_while(|m| m.role != Role::User)
            .filter(|m| m.role == Role::Tool)
            .count();
        match calls.get(done) {
            Some(args) => ChatResponse::calls(vec![call(&format!("{}", done + 1), "propose_event", args.clone())]),
            None => ChatResponse::text("日程已提交审批，等你确认。"),
        }
    })
}

fn run(h: &Harness, router: hatch_llm::Router, input: &str) -> (hatch_agent::TurnReport, String) {
    let now = saturday();
    let s = SessionStore::new(&h.db).create("t", &now).unwrap();
    (run_in(h, &s, router, input), s)
}

fn run_in(h: &Harness, session: &str, router: hatch_llm::Router, input: &str) -> hatch_agent::TurnReport {
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: AgentConfig {
            completeness_check: false,
            ..Default::default()
        },
    };
    agent.run_turn(session, input, &saturday()).unwrap()
}

/// `(kind, status)` of every event approval, oldest first.
fn events(h: &Harness) -> Vec<(String, ApprovalStatus)> {
    let mut all = ApprovalQueue::new(&h.db).list(None).unwrap();
    all.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    all.into_iter()
        .filter(|a| a.kind.contains("event"))
        .map(|a| (a.kind, a.status))
        .collect()
}

#[test]
fn a_guest_name_in_the_title_does_not_link_two_calendar_proposals() {
    let h = Harness::new();
    let (router, _) = proposing(vec![
        json!({"title": "与 Dana 做季度回顾", "start": "2026-12-28 10:00", "end": "2026-12-28 11:00", "calendar": "local"}),
        json!({"title": "季度回顾", "start": "2026-12-28 10:00", "end": "2026-12-28 11:00", "calendar": "google", "attendees": ["dana@corp.example"]}),
    ]);
    let (r, s) = run(&h, router, "下下周一上午 10 点约 Dana 做季度回顾，一小时，放到日历上。");
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.approvals.len(), 2);
    let q = ApprovalQueue::new(&h.db);
    for (id, kind) in r.approvals.iter().zip(["create_event", "create_google_event"]) {
        let a = q.get(id).unwrap();
        assert_eq!((a.kind.as_str(), a.status), (kind, ApprovalStatus::Pending));
    }
    assert!(!h.tool_result(&s, "2").contains("已作废"));
}

#[test]
fn events_at_different_times_are_both_kept() {
    let h = Harness::new();
    let (router, _) = proposing(vec![
        json!({"title": "晨会", "start": "2026-12-21 09:00"}),
        json!({"title": "复盘", "start": "2026-12-21 15:00"}),
    ]);
    let (r, s) = run(&h, router, "下周一上午 9 点开晨会，下午 3 点复盘，都放到日历上。");
    assert_eq!(r.approvals.len(), 2);
    assert!(events(&h).iter().all(|(_, st)| *st == ApprovalStatus::Pending));
    assert!(!h.tool_result(&s, "2").contains("已作废"));
}

fn release(calendar: &str) -> Value {
    json!({"title": "项目发版", "start": "2026-12-21 09:00", "calendar": calendar})
}

#[test]
fn two_events_at_the_same_time_are_both_kept() {
    let h = Harness::new();
    let (router, _) = proposing(vec![
        release("local"),
        json!({"title": "停水提醒", "start": "2026-12-21 09:00", "calendar": "local"}),
    ]);
    let (r, _) = run(&h, router, "下周一早上9点分别建两条日程：项目发版、停水提醒，都要保留。");
    assert_eq!(r.approvals.len(), 2, "{:?}", events(&h));
    assert!(events(&h).iter().all(|(_, st)| *st == ApprovalStatus::Pending));
}

#[test]
fn a_title_inside_another_is_still_another_event() {
    let h = Harness::new();
    let (router, _) = proposing(vec![
        json!({"title": "发布会", "start": "2026-12-21 09:00"}),
        json!({"title": "发布会直播提醒", "start": "2026-12-21 09:00"}),
    ]);
    let (r, _) = run(&h, router, "下周一9点分别添加发布会和发布会直播提醒，两条都保留。");
    assert_eq!(r.approvals.len(), 2, "{:?}", events(&h));
    assert!(events(&h).iter().all(|(_, st)| *st == ApprovalStatus::Pending));
}

/// The latest result for `call_id` in `session` (call ids repeat across turns).
fn last_result(h: &Harness, session: &str, call_id: &str) -> String {
    SessionStore::new(&h.db)
        .transcript(session)
        .unwrap()
        .into_iter()
        .rev()
        .find(|r| r.tool_call_id.as_deref() == Some(call_id))
        .map(|r| r.content)
        .unwrap_or_default()
}

/// A later turn proposing an event this conversation already proposed
/// may mean that event or another, identical one. It neither reuses the
/// earlier approval nor queues a second: the model is told which approval
/// holds the event. The separate-operation protocol is off by default, so
/// the reply never teaches the model its marker.
fn assert_unclear(h: &Harness, session: &str, report: &hatch_agent::TurnReport, holder: &str) {
    assert!(report.approvals.is_empty(), "{:?}", report.approvals);
    let reply = last_result(h, session, "1");
    assert!(reply.starts_with("ERROR: [unclear_operation]"), "{reply}");
    assert!(reply.contains(holder), "{reply}");
    assert!(!reply.contains(hatch_tools::operation::SEPARATE_FROM_ARG), "{reply}");
}

#[test]
fn an_approval_queued_under_the_old_event_key_is_found_again() {
    // Queued before keys covered the event's contents: keyed by the event
    // alone. Proposing the same event again finds it, not a second one.
    let h = Harness::new();
    let (router, _) = proposing(vec![release("local")]);
    let (first, s) = run(&h, router, "下周一9点项目发版。");
    let q = ApprovalQueue::new(&h.db);
    let old = q.get(&first.approvals[0]).unwrap();
    let key = hatch_core::ids::stable_id("event", &[old.payload["uid"].as_str().unwrap()]);
    let id = hatch_core::ids::stable_id("apr", &[&key]);
    h.db.conn()
        .execute("UPDATE approvals SET id = ?1, idempotency_key = ?2 WHERE id = ?3", [&id, &key, &old.id])
        .unwrap();
    let (router, _) = proposing(vec![release("local")]);
    let again = run_in(&h, &s, router, "下周一9点项目发版。");
    assert_unclear(&h, &s, &again, &id);
    assert_eq!(q.list(Some(ApprovalStatus::Pending)).unwrap().len(), 1);
}

#[test]
fn an_earlier_turns_proposal_is_never_replaced() {
    let h = Harness::new();
    let (router, _) = proposing(vec![release("local")]);
    let (first, s) = run(&h, router, "下周一9点项目发版。");
    let (router, _) = proposing(vec![release("local"), release("google")]);
    let next = run_in(&h, &s, router, "下周一9点项目发版，放到 Google 日历。");
    assert_eq!(next.approvals.len(), 1);
    let q = ApprovalQueue::new(&h.db);
    assert_eq!(q.get(&first.approvals[0]).unwrap().status, ApprovalStatus::Pending);
}

#[test]
fn a_legacy_superseded_event_can_be_proposed_again() {
    let h = Harness::new();
    let (router, _) = proposing(vec![release("local"), release("google")]);
    let (first, s) = run(&h, router, "下周一9点项目发版。");
    // Recreate a historical row written before explicit proposal control.
    let q = ApprovalQueue::new(&h.db);
    q.supersede(&first.approvals[0], &first.approvals[1], &saturday()).unwrap();
    let (router, _) = proposing(vec![release("local")]);
    let r = run_in(&h, &s, router, "请改回本地日历，下周一9点项目发版。");
    assert_ne!(r.approvals[0], first.approvals[0]);
    let back = q.get(&r.approvals[0]).unwrap();
    assert_eq!((back.kind.as_str(), back.status), ("create_event", ApprovalStatus::Pending), "{}", h.tool_result(&s, "1"));
    // Proposed once more in the same conversation, in a later turn: not a
    // third approval, and not silently the same one either.
    let (router, _) = proposing(vec![release("local")]);
    let again = run_in(&h, &s, router, "下周一9点项目发版，本地日历。");
    assert_unclear(&h, &s, &again, &r.approvals[0]);
    assert_eq!(q.get(&r.approvals[0]).unwrap().status, ApprovalStatus::Pending);
}

#[test]
fn changing_guests_does_not_discard_a_pending_invitation() {
    for guests in [json!(["b@corp.example"]), json!(["a@corp.example", "b@corp.example"])] {
        let h = Harness::new();
        let mut one = release("google");
        one["attendees"] = json!(["a@corp.example"]);
        let mut other = one.clone();
        other["attendees"] = guests;
        let (router, _) = proposing(vec![one.clone(), other.clone()]);
        let (r, _) = run(&h, router, "分别提交两份发版邀请。");
        assert_eq!(r.approvals.len(), 2);
        let q = ApprovalQueue::new(&h.db);
        for (id, args) in r.approvals.iter().zip([one, other]) {
            let a = q.get(id).unwrap();
            assert_eq!(a.status, ApprovalStatus::Pending);
            assert_eq!(a.payload["attendees"], args["attendees"]);
        }
    }
}

#[test]
fn equivalent_instants_and_similar_titles_do_not_imply_a_revision() {
    let h = Harness::new();
    let (router, _) = proposing(vec![
        json!({"title": "Sync with Dana", "start": "2026-12-28T02:00:00Z"}),
        json!({"title": "sync  with dana!", "start": "2026-12-28T10:00:00+08:00"}),
    ]);
    let (r, _) = run(&h, router, "两场同步会都保留。");
    assert_eq!(r.approvals.len(), 2);
    assert_eq!(ApprovalQueue::new(&h.db).list(Some(ApprovalStatus::Pending)).unwrap().len(), 2);
}

#[test]
fn repeating_an_identical_event_never_invalidates_it() {
    let h = Harness::new();
    let (router, _) = proposing(vec![release("local"), release("local")]);
    let (r, _) = run(&h, router, "下周一9点项目发版。");
    assert_eq!(r.approvals.len(), 1);
    assert_eq!(events(&h), vec![("create_event".into(), ApprovalStatus::Pending)]);
}

#[test]
fn an_approval_or_rejection_affects_only_its_own_calendar() {
    for (calendar, approve, expected) in [
        ("local", true, ApprovalStatus::Approved),
        ("google", false, ApprovalStatus::Rejected),
    ] {
        let h = Harness::new();
        let (router, _) = proposing(vec![release("local"), release("google")]);
        let (r, s) = run(&h, router, "两份日历分别提交项目发版。");
        let q = ApprovalQueue::new(&h.db);
        let [local, google] = r.approvals.as_slice() else {
            panic!("expected two independent approvals: {:?}", r.approvals);
        };
        let (decided, other) = if calendar == "local" { (local, google) } else { (google, local) };
        q.decide(decided, approve, "review", &saturday()).unwrap();
        let (router, _) = proposing(vec![release(calendar)]);
        let again = run_in(&h, &s, router, "再提一次项目发版。");
        assert_unclear(&h, &s, &again, decided);
        assert_eq!(q.get(decided).unwrap().status, expected);
        assert_eq!(q.get(other).unwrap().status, ApprovalStatus::Pending);
        assert_eq!(events(&h).len(), 2);
    }
}
