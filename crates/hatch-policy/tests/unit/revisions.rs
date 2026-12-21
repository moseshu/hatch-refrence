use super::*;
use crate::action::ActionClass;
use chrono::Duration;
use hatch_store::Db;
use serde_json::json;

const ORIGIN: &str = "chat:s1";
const TURN: &str = "turn-1";

fn proposal(key: &str, qty: i64) -> NewApproval {
    NewApproval {
        idempotency_key: key.into(),
        kind: "connector_call".into(),
        class: ActionClass::ExecCommand,
        title: "reserve stock".into(),
        preview: format!("reserve {qty}"),
        payload: json!({"connector": "stock", "op": "reserve", "arguments": {"qty": qty}}),
        reasons: vec!["default".into()],
        origin: ORIGIN.into(),
        turn_id: TURN.into(),
        ttl: Duration::hours(1),
    }
}

/// The target test proposals act on: their connector operation.
fn same_op(old: &Approval, new: &NewApproval) -> bool {
    old.payload["connector"] == new.payload["connector"] && old.payload["op"] == new.payload["op"]
}

fn request(id: &str, version: i64, request_id: &str, key: &str, qty: i64) -> RevisionRequest {
    RevisionRequest {
        approval_id: id.into(),
        expected_version: version,
        request_id: request_id.into(),
        origin: ORIGIN.into(),
        turn_id: TURN.into(),
        action_key: key.into(),
        proposal: proposal(key, qty),
    }
}

fn created(r: Revised) -> (String, String, i64) {
    match r {
        Revised::Created { id, operation, version } => (id, operation, version),
        other => panic!("expected a new version, got {other:?}"),
    }
}

fn refused(r: Revised) -> RevisionRefusal {
    match r {
        Revised::Refused(why) => why,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn pending_count(q: &ApprovalQueue) -> usize {
    q.list(Some(ApprovalStatus::Pending)).unwrap().len()
}

#[test]
fn a_revision_replaces_one_pending_version_and_keeps_the_other_operation() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = q.submit(&proposal("a-200", 200), &now).unwrap().id().to_string();
    let b = q.submit(&proposal("b-200", 200), &now).unwrap().id().to_string();

    let (a2, operation, version) = created(q.revise(&request(&a, 1, "r1", "a-150", 150), &now, &same_op).unwrap());
    assert_eq!((operation.as_str(), version), (a.as_str(), 2));

    let old = q.get(&a).unwrap();
    assert_eq!(old.status, ApprovalStatus::Invalidated);
    assert_eq!(old.superseded_by(), Some(a2.as_str()));
    assert!(q.decide(&a, true, "late", &now).is_err(), "the old version can never be approved");

    let new = q.get(&a2).unwrap();
    assert_eq!(new.status, ApprovalStatus::Pending);
    assert_eq!(new.payload["arguments"], json!({"qty": 150}));
    assert!(new.payload_intact());
    assert_eq!((new.origin.as_str(), new.turn_id.as_str()), (ORIGIN, TURN));
    assert_eq!(
        q.version_of(&a2).unwrap(),
        ProposalVersion { operation: a.clone(), version: 2, previous: Some(a.clone()) }
    );
    assert_eq!(q.successor_of(&a).unwrap(), Some(a2.clone()));

    // The independent operation is untouched.
    let other = q.get(&b).unwrap();
    assert_eq!(other.status, ApprovalStatus::Pending);
    assert_eq!(other.payload["arguments"], json!({"qty": 200}));
    assert_eq!(q.version_of(&b).unwrap().version, 1);
    assert_eq!(pending_count(&q), 2);
    // Nothing was attempted.
    assert!(crate::ledger::ActionLedger::new(&db).status(&new.idempotency_key).unwrap().is_none());
}

#[test]
fn a_retried_request_returns_its_version_and_a_reused_or_stale_one_writes_nothing() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = q.submit(&proposal("a-200", 200), &now).unwrap().id().to_string();
    let (a2, ..) = created(q.revise(&request(&a, 1, "r1", "a-150", 150), &now, &same_op).unwrap());

    // The same request again: the same version, no second one.
    assert_eq!(
        q.revise(&request(&a, 1, "r1", "a-150", 150), &now, &same_op).unwrap(),
        Revised::Replayed { id: a2.clone(), operation: a.clone(), version: 2 }
    );
    // The same request id asking for something else.
    assert_eq!(
        refused(q.revise(&request(&a, 1, "r1", "a-120", 120), &now, &same_op).unwrap()),
        RevisionRefusal::RequestReused
    );
    // Another request against the version already revised.
    assert_eq!(
        refused(q.revise(&request(&a, 1, "r2", "a-120", 120), &now, &same_op).unwrap()),
        RevisionRefusal::Stale { latest: 2 }
    );
    // Against the current approval but a version the caller never saw.
    assert_eq!(
        refused(q.revise(&request(&a2, 1, "r3", "a-120", 120), &now, &same_op).unwrap()),
        RevisionRefusal::Stale { latest: 2 }
    );
    assert_eq!(pending_count(&q), 1);
    // A replay is answered only within the revised approval's scope:
    // another turn of the same conversation, or another conversation,
    // gets nothing back, not even the version it would have created.
    let mut other_turn = request(&a, 1, "r1", "a-150", 150);
    other_turn.turn_id = "turn-2".into();
    assert_eq!(refused(q.revise(&other_turn, &now, &same_op).unwrap()), RevisionRefusal::OtherTurn);
    let mut other_origin = request(&a, 1, "r1", "a-150", 150);
    other_origin.origin = "chat:other".into();
    assert_eq!(refused(q.revise(&other_origin, &now, &same_op).unwrap()), RevisionRefusal::Unknown);

    // The current version revises on: one chain, one operation.
    let (a3, operation, version) = created(q.revise(&request(&a2, 2, "r4", "a-120", 120), &now, &same_op).unwrap());
    assert_eq!((operation.as_str(), version), (a.as_str(), 3));
    assert_eq!(q.version_of(&a3).unwrap().previous, Some(a2.clone()));
    assert_eq!(pending_count(&q), 1);
}

#[test]
fn what_cannot_be_revised_is_refused_without_writing() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let check = |id: &str, mut req: RevisionRequest, at: &Timestamp, want: RevisionRefusal| {
        req.approval_id = id.to_string();
        let before = q.list(None).unwrap().len();
        assert_eq!(refused(q.revise(&req, at, &same_op).unwrap()), want, "{id}");
        assert_eq!(q.list(None).unwrap().len(), before, "{id}: nothing queued");
        assert_eq!(q.successor_of(id).unwrap(), None, "{id}: nothing linked");
    };
    let base = || request("", 1, "r", "new-key", 150);
    let a = q.submit(&proposal("a", 200), &now).unwrap().id().to_string();

    check("apr_missing", base(), &now, RevisionRefusal::Unknown);
    // Another origin's approval is not told apart from a missing one.
    let mut theirs = proposal("theirs", 200);
    theirs.origin = "chat:other".into();
    let theirs = q.submit(&theirs, &now).unwrap().id().to_string();
    check(&theirs, base(), &now, RevisionRefusal::Unknown);
    // Another turn, or no turn at all.
    let mut later = base();
    later.turn_id = "turn-2".into();
    check(&a, later, &now, RevisionRefusal::OtherTurn);
    let mut unbound = base();
    unbound.turn_id = String::new();
    check(&a, unbound, &now, RevisionRefusal::OtherTurn);
    // Past its deadline, swept or not.
    check(&a, base(), &(now + Duration::hours(2)), RevisionRefusal::Expired);
    // Another kind of action, or the same proposal again.
    let mut other_kind = base();
    other_kind.proposal.kind = "send_email".into();
    check(&a, other_kind, &now, RevisionRefusal::DifferentAction);
    let mut other_class = base();
    other_class.proposal.class = ActionClass::WriteFile;
    check(&a, other_class, &now, RevisionRefusal::DifferentAction);
    // One kind and class, another target: another connector operation.
    let mut other_target = base();
    other_target.proposal.payload["op"] = json!("discard");
    check(&a, other_target, &now, RevisionRefusal::DifferentAction);
    // A target the executor cannot identify is not the same target.
    let before = q.list(None).unwrap().len();
    let mut req = base();
    req.approval_id = a.clone();
    assert_eq!(refused(q.revise(&req, &now, &|_, _| false).unwrap()), RevisionRefusal::DifferentAction);
    assert_eq!(q.list(None).unwrap().len(), before);
    check(&a, request("", 1, "r", "new-key", 200), &now, RevisionRefusal::Unchanged);
    // A key that holds another approval is not this operation's.
    let b = q.submit(&proposal("b", 150), &now).unwrap().id().to_string();
    check(&a, request("", 1, "r", "b", 150), &now, RevisionRefusal::KeyTaken);
    assert_eq!(q.get(&b).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Pending);

    // Decided, attempted or bound to a task.
    let approved = q.submit(&proposal("approved", 200), &now).unwrap().id().to_string();
    q.decide(&approved, true, "ok", &now).unwrap();
    check(&approved, base(), &now, RevisionRefusal::NotPending(ApprovalStatus::Approved));
    let rejected = q.submit(&proposal("rejected", 200), &now).unwrap().id().to_string();
    q.decide(&rejected, false, "no", &now).unwrap();
    check(&rejected, base(), &now, RevisionRefusal::NotPending(ApprovalStatus::Rejected));
    let attempted = q.submit(&proposal("attempted", 200), &now).unwrap().id().to_string();
    crate::ledger::ActionLedger::new(&db).begin("attempted", "connector_call", &now).unwrap();
    check(&attempted, base(), &now, RevisionRefusal::Attempted);
    let bound = q.submit(&proposal("bound", 200), &now).unwrap().id().to_string();
    db.conn()
        .execute(
            "INSERT INTO task_approvals(task_id, approval_id, plan_version, step_id, created_at) VALUES('t1', ?1, 1, 's1', ?2)",
            params![bound, to_rfc3339(&now)],
        )
        .unwrap();
    check(&bound, base(), &now, RevisionRefusal::Bound);
    assert_eq!(q.get(&bound).unwrap().status, ApprovalStatus::Pending);

    // The same action as the new proposal, approved elsewhere and not
    // finished (or of unknown outcome): no revision may propose it.
    let mut elsewhere = proposal("busy", 150);
    elsewhere.origin = "chat:other".into();
    let elsewhere = q.submit(&elsewhere, &now).unwrap().id().to_string();
    q.decide(&elsewhere, true, "ok", &now).unwrap();
    let mut busy = request("", 1, "r", "busy#origin:chat:s1", 150);
    busy.action_key = "busy".into();
    check(&a, busy, &now, RevisionRefusal::Unsettled);
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(q.get(&elsewhere).unwrap().status, ApprovalStatus::Approved);

    // A stored payload that no longer matches its hash is kept as it is.
    let damaged = q.submit(&proposal("damaged", 200), &now).unwrap().id().to_string();
    db.conn()
        .execute("UPDATE approvals SET payload = '{}' WHERE id = ?1", params![damaged])
        .unwrap();
    assert!(!q.get(&damaged).unwrap().payload_intact());
    check(&damaged, base(), &now, RevisionRefusal::Damaged);
    let kept = q.get(&damaged).unwrap();
    assert_eq!((kept.status, kept.payload.clone()), (ApprovalStatus::Pending, json!({})));
}

#[test]
fn a_revision_that_cannot_commit_leaves_the_old_version_pending() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = q.submit(&proposal("a-200", 200), &now).unwrap().id().to_string();
    // The revision runs inside an enclosing transaction that then fails,
    // as a crash after every revision write and before the commit would.
    let failed: Result<()> = db.transaction(|_| {
        created(q.revise(&request(&a, 1, "r1", "a-150", 150), &now, &same_op)?);
        Err(Error::Invalid("crash before commit".into()))
    });
    assert!(failed.is_err());
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Pending);
    assert!(q.by_key("a-150").unwrap().is_none(), "no orphan new version");
    assert_eq!(q.successor_of(&a).unwrap(), None);
    assert_eq!(q.version_of(&a).unwrap().version, 1);
    // The same request then succeeds once, as if never tried.
    let (a2, ..) = created(q.revise(&request(&a, 1, "r1", "a-150", 150), &now, &same_op).unwrap());
    assert_eq!(q.successor_of(&a).unwrap(), Some(a2));
    assert_eq!(pending_count(&q), 1);
}

/// A fresh database file with `n` pending proposals, keyed `race-{i}`.
fn racing(n: usize) -> (std::path::PathBuf, Vec<String>) {
    let dir = std::env::temp_dir().join(hatch_core::ids::random_id("revisions-race"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hatch.db");
    let db = Db::open(&path).unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let ids = (0..n)
        .map(|i| q.submit(&proposal(&format!("race-{i}"), 200), &now).unwrap().id().to_string())
        .collect();
    (path, ids)
}

/// Runs `op` on every id from its own connection once both sides are ready.
fn race(
    path: std::path::PathBuf,
    ids: Vec<String>,
    start: std::sync::Arc<std::sync::Barrier>,
    op: fn(&ApprovalQueue, usize, &str, &Timestamp) -> bool,
) -> std::thread::JoinHandle<Vec<bool>> {
    std::thread::spawn(move || {
        let db = Db::open(&path).unwrap();
        let q = ApprovalQueue::new(&db);
        let now = hatch_core::time::now();
        start.wait();
        ids.iter().enumerate().map(|(i, id)| op(&q, i, id, &now)).collect()
    })
}

fn revised(q: &ApprovalQueue, i: usize, id: &str, now: &Timestamp, side: &str, qty: i64) -> bool {
    let req = request(id, 1, &format!("{side}-{i}"), &format!("race-{i}-{side}"), qty);
    matches!(q.revise(&req, now, &same_op).unwrap(), Revised::Created { .. })
}

#[test]
fn two_concurrent_revisions_of_one_version_never_both_succeed() {
    let (path, ids) = racing(100);
    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let left = race(path.clone(), ids.clone(), start.clone(), |q, i, id, now| revised(q, i, id, now, "left", 150));
    let right = race(path.clone(), ids.clone(), start, |q, i, id, now| revised(q, i, id, now, "right", 120));
    let (left, right) = (left.join().unwrap(), right.join().unwrap());
    let db = Db::open(&path).unwrap();
    let q = ApprovalQueue::new(&db);
    for (i, id) in ids.iter().enumerate() {
        assert_ne!(left[i], right[i], "exactly one revision wins {id}");
        let successor = q.successor_of(id).unwrap().expect("the winner is linked");
        let qty = if left[i] { 150 } else { 120 };
        assert_eq!(q.get(&successor).unwrap().payload["arguments"]["qty"], json!(qty), "{id}");
        let loser = if left[i] { "right" } else { "left" };
        assert!(q.by_key(&format!("race-{i}-{loser}")).unwrap().is_none(), "{id}: no orphan");
    }
    assert_eq!(pending_count(&q), ids.len());
    drop(db);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_concurrent_decision_and_revision_never_both_succeed() {
    for approve in [true, false] {
        let (path, ids) = racing(100);
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let decide = if approve {
            race(path.clone(), ids.clone(), start.clone(), |q, _, id, now| q.decide(id, true, "ok", now).is_ok())
        } else {
            race(path.clone(), ids.clone(), start.clone(), |q, _, id, now| q.decide(id, false, "no", now).is_ok())
        };
        let revise = race(path.clone(), ids.clone(), start, |q, i, id, now| revised(q, i, id, now, "rev", 150));
        let (decided, revised_ok) = (decide.join().unwrap(), revise.join().unwrap());
        let db = Db::open(&path).unwrap();
        let q = ApprovalQueue::new(&db);
        for (i, id) in ids.iter().enumerate() {
            assert_ne!(decided[i], revised_ok[i], "approve={approve}: exactly one wins {id}");
            let old = q.get(id).unwrap();
            if decided[i] {
                let want = if approve { ApprovalStatus::Approved } else { ApprovalStatus::Rejected };
                assert_eq!(old.status, want, "{id}");
                assert_eq!(q.successor_of(id).unwrap(), None, "{id}: a decision first leaves no successor");
                assert!(q.by_key(&format!("race-{i}-rev")).unwrap().is_none(), "{id}");
            } else {
                assert_eq!(old.status, ApprovalStatus::Invalidated, "{id}");
                assert!(q.successor_of(id).unwrap().is_some(), "{id}");
            }
        }
        drop(db);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
