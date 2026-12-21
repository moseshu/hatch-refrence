use super::*;
use serde_json::json;

fn new(key: &str) -> NewApproval {
    NewApproval {
        turn_id: String::new(),
        idempotency_key: key.into(),
        kind: "send_email".into(),
        class: ActionClass::SendMessage,
        title: "回复王总".into(),
        preview: "To: boss@corp.com\n收到，明天交。".into(),
        payload: json!({"to": ["boss@corp.com"], "body": "收到，明天交。"}),
        reasons: vec!["default".into()],
        origin: "test".into(),
        ttl: Duration::hours(1),
    }
}

#[test]
fn submit_is_idempotent() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = q.submit(&new("k1"), &now).unwrap();
    assert!(matches!(a, SubmitOutcome::Created(_)));
    let b = q.submit(&new("k1"), &now).unwrap();
    assert_eq!(b, SubmitOutcome::Existing(a.id().into(), ApprovalStatus::Pending));
    assert_eq!(q.list(Some(ApprovalStatus::Pending)).unwrap().len(), 1);
    assert!(q.get(a.id()).unwrap().payload_intact());
}

#[test]
fn decisions_and_expiry() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = q.submit(&new("a"), &now).unwrap();
    assert_eq!(q.decide(a.id(), true, "ok", &now).unwrap(), ApprovalStatus::Approved);
    assert!(q.decide(a.id(), true, "again", &now).is_err());
    let b = q.submit(&new("b"), &now).unwrap();
    let later = now + Duration::hours(2);
    // Approving after the deadline does NOT approve.
    assert_eq!(q.decide(b.id(), true, "late", &later).unwrap(), ApprovalStatus::Expired);
    let c = q.submit(&new("c"), &now).unwrap();
    assert_eq!(q.expire_due(&later).unwrap(), 1);
    assert_eq!(q.get(c.id()).unwrap().status, ApprovalStatus::Expired);
    q.mark_executed(a.id(), "sent", &now).unwrap();
    assert_eq!(q.get(a.id()).unwrap().status, ApprovalStatus::Executed);
    assert_eq!(q.list(None).unwrap().len(), 3);
}

#[test]
fn refuses_secret_content() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let mut a = new("s");
    a.preview = "你的验证码是 889911".into();
    assert!(q.submit(&a, &hatch_core::time::now()).is_err());
}

/// M1 (§10.2): a pending or approved entry can be invalidated by a
/// plan version bump; an invalidated entry can never be decided or
/// executed, and an already-executed or rejected one cannot be
/// invalidated.
#[test]
fn invalidate_is_terminal_and_blocks_decision() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = q.submit(&new("inv-a"), &now).unwrap();
    q.invalidate(a.id(), "计划已更新", &now).unwrap();
    assert_eq!(
        q.get(a.id()).unwrap().status,
        ApprovalStatus::Invalidated
    );
    assert!(q.decide(a.id(), true, "late", &now).is_err());
    assert!(q.invalidate(a.id(), "again", &now).is_err());
    // Approved but not executed CAN be invalidated (it never ran).
    let b = q.submit(&new("inv-b"), &now).unwrap();
    q.decide(b.id(), true, "ok", &now).unwrap();
    q.invalidate(b.id(), "计划已更新", &now).unwrap();
    assert_eq!(
        q.get(b.id()).unwrap().status,
        ApprovalStatus::Invalidated
    );
    // Executed and rejected entries keep their outcome.
    let c = q.submit(&new("inv-c"), &now).unwrap();
    q.decide(c.id(), true, "ok", &now).unwrap();
    q.mark_executed(c.id(), "sent", &now).unwrap();
    assert!(q.invalidate(c.id(), "too late", &now).is_err());
    let d = q.submit(&new("inv-d"), &now).unwrap();
    q.decide(d.id(), false, "no", &now).unwrap();
    assert!(q.invalidate(d.id(), "too late", &now).is_err());
}

#[test]
fn active_browser_submit_tracks_pending_and_approved_window() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let browser_submit = |key: &str, session: &str| NewApproval {
        turn_id: String::new(),
        idempotency_key: key.into(),
        kind: "browser_click".into(),
        class: ActionClass::BrowserSubmit,
        title: "浏览器提交：「提交」".into(),
        preview: "submit".into(),
        payload: json!({"session": session, "ref": 1}),
        reasons: vec!["submit".into()],
        origin: "chat:s1".into(),
        ttl: Duration::hours(2),
    };

    // Non-submit approval on the same session does not block.
    let mut nav = browser_submit("nav-1", "bs_1");
    nav.class = ActionClass::FetchWeb;
    q.submit(&nav, &now).unwrap();
    assert!(q.active_browser_submit_for_session("bs_1", &now).unwrap().is_none());

    // Pending submit blocks only its own session.
    let a1 = q.submit(&browser_submit("sub-1", "bs_1"), &now).unwrap();
    assert_eq!(q.active_browser_submit_for_session("bs_1", &now).unwrap().unwrap().id, a1.id());
    assert!(q.active_browser_submit_for_session("bs_2", &now).unwrap().is_none());

    // Approved-but-not-yet-executed still blocks, even past expires_at.
    q.decide(a1.id(), true, "ok", &now).unwrap();
    let after_ttl = now + Duration::hours(3);
    let active = q.active_browser_submit_for_session("bs_1", &after_ttl).unwrap().unwrap();
    assert_eq!(active.id, a1.id());
    assert_eq!(active.status, ApprovalStatus::Approved);

    // Executed unlocks.
    q.mark_executed(a1.id(), "done", &now).unwrap();
    assert!(q.active_browser_submit_for_session("bs_1", &now).unwrap().is_none());

    // Multiple pending submits: resolving one keeps locked until all resolve.
    let a2 = q.submit(&browser_submit("sub-2", "bs_1"), &now).unwrap();
    let a3 = q.submit(&browser_submit("sub-3", "bs_1"), &now).unwrap();
    q.decide(a2.id(), false, "no", &now).unwrap();
    assert_eq!(q.active_browser_submit_for_session("bs_1", &now).unwrap().unwrap().id, a3.id());
    q.invalidate(a3.id(), "cancelled", &now).unwrap();
    assert!(q.active_browser_submit_for_session("bs_1", &now).unwrap().is_none());

    // Naturally expired pending approval unlocks even before expire_due() runs.
    let a4 = q.submit(&browser_submit("sub-4", "bs_exp"), &now).unwrap();
    assert_eq!(q.active_browser_submit_for_session("bs_exp", &now).unwrap().unwrap().id, a4.id());
    assert!(q.active_browser_submit_for_session("bs_exp", &after_ttl).unwrap().is_none());
    assert_eq!(q.get(a4.id()).unwrap().status, ApprovalStatus::Pending);
}

#[test]
fn latest_executed_browser_submit_is_scoped_to_origin_and_session() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let make = |key: &str, origin: &str, session: &str| NewApproval {
        turn_id: String::new(),
        idempotency_key: key.into(),
        kind: "browser_click".into(),
        class: ActionClass::BrowserSubmit,
        title: "浏览器提交：「提交」".into(),
        preview: "submit".into(),
        payload: json!({"session": session, "ref": 1}),
        reasons: vec!["submit".into()],
        origin: origin.into(),
        ttl: Duration::hours(2),
    };
    let a1 = q.submit(&make("k1", "chat:s1", "bs_1"), &now).unwrap();
    // Pending is not returned.
    assert!(q
        .latest_executed_browser_submit_for_session("chat:s1", "bs_1")
        .unwrap()
        .is_none());
    q.decide(a1.id(), true, "ok", &now).unwrap();
    q.mark_executed(a1.id(), "result-1", &now).unwrap();

    // Wrong origin or wrong session is not returned.
    assert!(q
        .latest_executed_browser_submit_for_session("chat:s2", "bs_1")
        .unwrap()
        .is_none());
    assert!(q
        .latest_executed_browser_submit_for_session("chat:s1", "bs_2")
        .unwrap()
        .is_none());
    assert_eq!(
        q.latest_executed_browser_submit_for_session("chat:s1", "bs_1")
            .unwrap()
            .unwrap()
            .id,
        a1.id()
    );

    // Newer executed submission supersedes older one.
    let later = now + Duration::seconds(10);
    let a2 = q.submit(&make("k2", "chat:s1", "bs_1"), &later).unwrap();
    q.decide(a2.id(), true, "ok", &later).unwrap();
    q.mark_executed(a2.id(), "result-2", &later).unwrap();
    assert_eq!(
        q.latest_executed_browser_submit_for_session("chat:s1", "bs_1")
            .unwrap()
            .unwrap()
            .id,
        a2.id()
    );
}

#[test]
fn a_superseded_approval_names_its_replacement_and_only_pending_ones_qualify() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let old = q.submit(&new("old"), &now).unwrap();
    q.supersede(old.id(), "apr_new", &now).unwrap();
    let a = q.get(old.id()).unwrap();
    assert_eq!(a.status, ApprovalStatus::Invalidated);
    assert_eq!(a.superseded_by(), Some("apr_new"));
    assert!(q.decide(old.id(), true, "late", &now).is_err());
    // Decided or otherwise invalidated approvals are not superseded ones.
    let decided = q.submit(&new("decided"), &now).unwrap();
    q.decide(decided.id(), true, "ok", &now).unwrap();
    assert!(q.supersede(decided.id(), "apr_new", &now).is_err());
    // The check and the update are one statement: the decision stands.
    let kept = q.get(decided.id()).unwrap();
    assert_eq!((kept.status, kept.note.as_str()), (ApprovalStatus::Approved, "ok"));
    let voided = q.submit(&new("voided"), &now).unwrap();
    q.invalidate(voided.id(), "plan moved on", &now).unwrap();
    assert_eq!(q.get(voided.id()).unwrap().superseded_by(), None);
}

#[test]
fn a_decision_and_a_supersede_in_either_order_leave_one_outcome() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    // Superseded first: it can no longer be approved.
    let first = q.submit(&new("superseded-first"), &now).unwrap();
    q.supersede(first.id(), "apr_new", &now).unwrap();
    assert!(q.decide(first.id(), true, "late", &now).is_err());
    assert_eq!(q.get(first.id()).unwrap().superseded_by(), Some("apr_new"));
    // Approved first: neither a supersede nor an expiry sweep undoes it.
    let second = q.submit(&new("approved-first"), &now).unwrap();
    q.decide(second.id(), true, "ok", &now).unwrap();
    assert!(q.supersede(second.id(), "apr_new", &now).is_err());
    assert_eq!(q.expire_due(&(now + Duration::days(30))).unwrap(), 0);
    assert_eq!(q.get(second.id()).unwrap().status, ApprovalStatus::Approved);
    // Rejected: not invalidated afterwards either.
    let third = q.submit(&new("rejected"), &now).unwrap();
    q.decide(third.id(), false, "no", &now).unwrap();
    assert!(q.invalidate(third.id(), "plan moved on", &now).is_err());
    assert_eq!(q.get(third.id()).unwrap().status, ApprovalStatus::Rejected);
}

/// Runs `op` on every id from its own connection once both sides are ready.
fn race(
    path: std::path::PathBuf,
    ids: Vec<String>,
    start: std::sync::Arc<std::sync::Barrier>,
    op: fn(&ApprovalQueue, &str, &Timestamp) -> bool,
) -> std::thread::JoinHandle<Vec<bool>> {
    std::thread::spawn(move || {
        let db = Db::open(&path).unwrap();
        let q = ApprovalQueue::new(&db);
        let now = hatch_core::time::now();
        start.wait();
        ids.iter().map(|id| op(&q, id, &now)).collect()
    })
}

#[test]
fn a_concurrent_decision_and_supersede_never_both_succeed() {
    // Two handles on one database, as a user approving from the CLI while
    // the agent supersedes from its own process.
    let dir = std::env::temp_dir().join(hatch_core::ids::random_id("approvals-race"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hatch.db");
    let ids: Vec<String> = {
        let db = Db::open(&path).unwrap();
        let q = ApprovalQueue::new(&db);
        let now = hatch_core::time::now();
        (0..200).map(|i| q.submit(&new(&format!("race-{i}")), &now).unwrap().id().to_string()).collect()
    };
    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let approve = race(path.clone(), ids.clone(), start.clone(), |q, id, now| q.decide(id, true, "ok", now).is_ok());
    let replace = race(path.clone(), ids.clone(), start, |q, id, now| q.supersede(id, "apr_new", now).is_ok());
    let (approved, replaced) = (approve.join().unwrap(), replace.join().unwrap());
    let db = Db::open(&path).unwrap();
    let q = ApprovalQueue::new(&db);
    for (i, id) in ids.iter().enumerate() {
        assert_ne!(approved[i], replaced[i], "exactly one writer wins {id}");
        let want = if approved[i] { ApprovalStatus::Approved } else { ApprovalStatus::Invalidated };
        assert_eq!(q.get(id).unwrap().status, want, "{id}");
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What one run of a recurring origin proposed is read back by its exact
/// origin: other runs of the same recurring origin and unrelated origins
/// stay out, and the rows come oldest first with their current status.
#[test]
fn for_origin_lists_only_that_runs_approvals_oldest_first() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let run = hatch_core::ids::run_origin("scheduled:report", "r1");
    let other_run = hatch_core::ids::run_origin("scheduled:report", "r2");
    let submit = |key: &str, origin: &str, title: &str, at| {
        let mut a = new(key);
        a.origin = origin.into();
        a.title = title.into();
        q.submit(&a, &at).unwrap().id().to_owned()
    };
    let first = submit("a", &run, "第一项", now);
    let second = submit("b", &run, "第二项", now + Duration::seconds(5));
    submit("c", &other_run, "另一轮", now + Duration::seconds(1));
    submit("d", "scheduled:report", "无运行标记", now + Duration::seconds(2));
    q.decide(&first, true, "ok", &now).unwrap();
    q.mark_executed(&first, "done", &now).unwrap();

    let rows = q.for_origin(&run).unwrap();
    let seen: Vec<_> = rows.iter().map(|a| (a.id.as_str(), a.status)).collect();
    assert_eq!(
        seen,
        [(first.as_str(), ApprovalStatus::Executed), (second.as_str(), ApprovalStatus::Pending)]
    );
    assert!(q.for_origin("scheduled:report#run:none").unwrap().is_empty());
}

/// The reporting record names an attempt an `approved` approval never
/// recorded, while the gating rule stays as it was: a lost update neither
/// settles the action for plan coverage nor reopens it.
#[test]
fn an_unrecorded_attempt_is_reported_without_changing_the_gating_rule() {
    use LedgerAttempt::*;
    for (ledger, record) in [
        (None, ExecutionRecord::Settled(ActionEffect::Waiting)),
        (Some("failed"), ExecutionRecord::Settled(ActionEffect::Waiting)),
        (Some("in_progress"), ExecutionRecord::Unrecorded(Started)),
        (Some("done"), ExecutionRecord::Unrecorded(Succeeded)),
        (Some(crate::ledger::REPORTED_ERROR), ExecutionRecord::Unrecorded(ReportedError)),
    ] {
        assert_eq!(execution_record_of(ApprovalStatus::Approved, ledger), record, "{ledger:?}");
        assert_eq!(effect_of(ApprovalStatus::Approved, ledger), ActionEffect::Waiting, "{ledger:?}");
    }
    for status in [ApprovalStatus::Executed, ApprovalStatus::Failed, ApprovalStatus::Pending] {
        for ledger in [None, Some("done"), Some("in_progress")] {
            assert_eq!(
                execution_record_of(status, ledger),
                ExecutionRecord::Settled(effect_of(status, ledger)),
                "{status:?} {ledger:?}"
            );
        }
    }
}
