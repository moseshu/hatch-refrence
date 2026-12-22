use super::*;
use crate::action::ActionClass;
use crate::approvals::NewApproval;
use crate::revisions::{Revised, RevisionRequest};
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

fn queued(q: &ApprovalQueue, key: &str, now: &Timestamp) -> String {
    q.submit(&proposal(key, 200), now).unwrap().id().to_string()
}

fn revise(q: &ApprovalQueue, id: &str, version: i64, new: NewApproval, now: &Timestamp) -> Revised {
    let req = RevisionRequest {
        approval_id: id.into(),
        expected_version: version,
        request_id: format!("revise-{}", new.idempotency_key),
        origin: ORIGIN.into(),
        turn_id: TURN.into(),
        action_key: new.idempotency_key.clone(),
        proposal: new,
    };
    q.revise(&req, now, &|_, _| true).unwrap()
}

fn revised(q: &ApprovalQueue, id: &str, version: i64, new: NewApproval, now: &Timestamp) -> String {
    match revise(q, id, version, new, now) {
        Revised::Created { id, .. } => id,
        other => panic!("expected a new version, got {other:?}"),
    }
}

fn audits(db: &Db, event: &str) -> usize {
    db.audit_tail(1000).unwrap().iter().filter(|e| e.event == event).count()
}

#[test]
fn a_view_shows_every_version_what_it_changed_and_what_it_did() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = queued(&q, "a", &now);
    let mut second = proposal("a2", 150);
    second.payload["arguments"]["note"] = json!("ring first");
    let a2 = revised(&q, &a, 1, second, &now);
    let a3 = revised(&q, &a2, 2, proposal("a3", 120), &now);

    // Asked by any of its versions, the operation is the same one.
    for (id, version) in [(&a, 1), (&a2, 2), (&a3, 3)] {
        let v = q.view_proposal(id, ORIGIN, &now).unwrap().unwrap();
        assert_eq!((v.approval.id.as_str(), v.version), (id.as_str(), version));
        assert_eq!((v.operation_id.as_str(), v.latest_id.as_str()), (a.as_str(), a3.as_str()));
        let ids: Vec<_> = v.versions.iter().map(|x| (x.version, x.id.as_str())).collect();
        assert_eq!(ids, vec![(1, a.as_str()), (2, a2.as_str()), (3, a3.as_str())]);
    }
    let v = q.proposal_history(&a3, &now).unwrap();
    assert_eq!(v.approval.preview, "reserve 120");
    assert_eq!(v.versions[0].changes, None, "a first version changed nothing");
    assert_eq!(
        v.versions[1].changes,
        Some(vec![
            FieldChange { path: "/arguments/note".into(), op: ChangeOp::Add, before: None, after: Some(json!("ring first")) },
            FieldChange { path: "/arguments/qty".into(), op: ChangeOp::Replace, before: Some(json!(200)), after: Some(json!(150)) },
        ])
    );
    assert_eq!(
        v.versions[2].changes,
        Some(vec![
            FieldChange { path: "/arguments/note".into(), op: ChangeOp::Remove, before: Some(json!("ring first")), after: None },
            FieldChange { path: "/arguments/qty".into(), op: ChangeOp::Replace, before: Some(json!(150)), after: Some(json!(120)) },
        ])
    );
    let outcomes: Vec<_> = v.versions.iter().map(|x| x.outcome).collect();
    assert_eq!(outcomes, vec!["not_run", "not_run", "waiting"]);

    // An attempt the approval never recorded is not told as waiting.
    q.decide(&a3, true, "ok", &now).unwrap();
    crate::ledger::ActionLedger::new(&db).begin("a3", "connector_call", &now).unwrap();
    assert_eq!(q.proposal_history(&a3, &now).unwrap().outcome, "uncertain");

    // Nobody else sees it, nor learns that it exists.
    assert!(q.view_proposal(&a3, "chat:other", &now).unwrap().is_none());
    assert!(q.view_proposal("apr_missing", ORIGIN, &now).unwrap().is_none());
}

/// No sweep has run: the deadline alone decides, in every version shown
/// and in what the holder of an old id is told, and looking writes nothing.
#[test]
fn a_version_past_its_deadline_reads_as_expired_before_any_sweep() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = queued(&q, "a", &now);
    let a2 = revised(&q, &a, 1, proposal("a2", 150), &now);
    let deadline = q.get(&a2).unwrap().expires_at;
    let state = |id: &str, at: &Timestamp| {
        let v = q.view_proposal(id, ORIGIN, at).unwrap().unwrap();
        let last = v.versions.last().unwrap();
        (v.approval.status, v.outcome, last.status, last.outcome)
    };
    use ApprovalStatus::{Expired, Invalidated, Pending};
    let before = deadline - Duration::seconds(1);
    assert_eq!(state(&a2, &before), (Pending, "waiting", Pending, "waiting"));
    for at in [deadline, deadline + Duration::hours(1)] {
        assert_eq!(state(&a2, &at), (Expired, "not_run", Expired, "not_run"));
        assert_eq!(state(&a, &at), (Invalidated, "not_run", Expired, "not_run"));
        assert!(q.closed_by_proposer(&a, &at).unwrap().unwrap().contains("expired"));
    }
    assert_eq!(q.get(&a2).unwrap().status, Pending);

    // Swept, it reads the same. An approved one has no deadline to miss.
    let later = deadline + Duration::hours(1);
    let b = queued(&q, "b", &now);
    q.decide(&b, true, "ok", &now).unwrap();
    q.expire_due(&later).unwrap();
    assert_eq!(state(&a2, &later), (Expired, "not_run", Expired, "not_run"));
    assert_eq!(state(&b, &later).0, ApprovalStatus::Approved);
}

/// A field set to null is there; a field left out is not.
#[test]
fn a_null_field_is_told_apart_from_an_absent_one() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let with = |key: &str, arguments: Value| {
        let mut p = proposal(key, 200);
        p.payload["arguments"] = arguments;
        p
    };
    let first = with("a", json!({"cleared": "ring", "dropped": null, "filled": null, "qty": 200}));
    let a = q.submit(&first, &now).unwrap().id().to_string();
    let second = with("a2", json!({"added": null, "cleared": null, "filled": "call", "qty": 200}));
    let a2 = revised(&q, &a, 1, second, &now);
    let v = serde_json::to_value(q.proposal_history(&a2, &now).unwrap()).unwrap();
    assert_eq!(
        v["versions"][1]["changes"],
        json!([
            {"path": "/arguments/added", "op": "add", "after": null},
            {"path": "/arguments/cleared", "op": "replace", "before": "ring", "after": null},
            {"path": "/arguments/dropped", "op": "remove", "before": null},
            {"path": "/arguments/filled", "op": "replace", "before": null, "after": "call"},
        ])
    );
}

#[test]
fn a_damaged_version_has_no_changes_to_report() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = queued(&q, "a", &now);
    let a2 = revised(&q, &a, 1, proposal("a2", 150), &now);
    db.conn()
        .execute("UPDATE approvals SET payload = '{}' WHERE id = ?1", params![a])
        .unwrap();
    let v = q.proposal_history(&a2, &now).unwrap();
    assert!(v.payload_intact);
    assert_eq!(v.versions[1].changes, None);
    assert!(!q.proposal_history(&a, &now).unwrap().payload_intact);
}

#[test]
fn a_cancellation_is_its_own_event_and_leaves_the_other_operation() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = queued(&q, "a", &now);
    let b = queued(&q, "b", &now);
    // A later turn of the same conversation may withdraw it.
    assert_eq!(q.cancel_proposal(&a, 1, ORIGIN, "turn-2", &now).unwrap(), Cancelled::Done);

    let ended = q.get(&a).unwrap();
    assert_eq!(ended.status, ApprovalStatus::Invalidated);
    assert_eq!(ended.superseded_by(), None);
    assert!(!ended.released(), "the same call repeated finds the cancelled proposal");
    let record = q.cancellation_of(&a).unwrap().unwrap();
    assert_eq!((record.origin.as_str(), record.turn_id.as_str()), (ORIGIN, "turn-2"));
    assert_eq!(audits(&db, "approval_cancelled"), 1);
    assert_eq!(audits(&db, "rejected"), 0, "nobody rejected it");
    let v = q.proposal_history(&a, &now).unwrap();
    assert!(v.cancelled.is_some() && v.versions[0].cancelled);
    assert_eq!(v.outcome, "not_run");

    // Again: the same answer, nothing written.
    assert_eq!(q.cancel_proposal(&a, 1, ORIGIN, "turn-3", &now).unwrap(), Cancelled::Already);
    assert_eq!(audits(&db, "approval_cancelled"), 1);
    assert_eq!(q.cancellation_of(&a).unwrap().unwrap(), record);
    // It can be neither decided nor revised afterwards.
    assert!(q.decide(&a, true, "late", &now).is_err());
    assert!(matches!(revise(&q, &a, 1, proposal("a2", 150), &now), Revised::Refused(_)));

    assert_eq!(q.get(&b).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(q.cancellation_of(&b).unwrap(), None);
    // A plan or a tool moving on is not a cancellation.
    q.invalidate(&b, "moved on", &now).unwrap();
    assert_eq!(q.cancellation_of(&b).unwrap(), None);
    assert_eq!(q.closed_by_proposer(&b, &now).unwrap(), None);
}

#[test]
fn what_cannot_be_cancelled_keeps_its_status() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let check = |id: &str, version: i64, origin: &str, at: &Timestamp, want: CancelRefusal| {
        let before = q.get(id).ok().map(|a| (a.status, a.note));
        let audited = audits(&db, "approval_cancelled");
        assert_eq!(q.cancel_proposal(id, version, origin, TURN, at).unwrap(), Cancelled::Refused(want), "{id}");
        assert_eq!(q.get(id).ok().map(|a| (a.status, a.note)), before, "{id}");
        assert_eq!(audits(&db, "approval_cancelled"), audited, "{id}");
        assert_eq!(q.cancellation_of(id).unwrap(), None, "{id}");
    };
    let a = queued(&q, "a", &now);
    check("apr_missing", 1, ORIGIN, &now, CancelRefusal::Unknown);
    check(&a, 1, "chat:other", &now, CancelRefusal::Unknown);
    check(&a, 1, "", &now, CancelRefusal::Unknown);
    check(&a, 2, ORIGIN, &now, CancelRefusal::Stale { latest: 1 });
    check(&a, 1, ORIGIN, &(now + Duration::hours(2)), CancelRefusal::Expired);
    // An old version, and the new one named by the version not seen.
    let a2 = revised(&q, &a, 1, proposal("a2", 150), &now);
    check(&a, 1, ORIGIN, &now, CancelRefusal::Stale { latest: 2 });
    check(&a2, 1, ORIGIN, &now, CancelRefusal::Stale { latest: 2 });

    let approved = queued(&q, "approved", &now);
    q.decide(&approved, true, "ok", &now).unwrap();
    check(&approved, 1, ORIGIN, &now, CancelRefusal::NotPending(ApprovalStatus::Approved));
    let rejected = queued(&q, "rejected", &now);
    q.decide(&rejected, false, "no", &now).unwrap();
    check(&rejected, 1, ORIGIN, &now, CancelRefusal::NotPending(ApprovalStatus::Rejected));
    // Done, reported an error, or of unknown outcome: it was attempted.
    let ledger = crate::ledger::ActionLedger::new(&db);
    for key in ["done", "errored", "unknown"] {
        let id = queued(&q, key, &now);
        q.decide(&id, true, "ok", &now).unwrap();
        ledger.begin(key, "connector_call", &now).unwrap();
        match key {
            "done" => {
                ledger.complete(key, "reserved", &now).unwrap();
                q.mark_executed(&id, "reserved", &now).unwrap();
            }
            "errored" => {
                ledger.reported_error(key, "half of it", &now).unwrap();
                q.mark_failed(&id, "half of it", &now).unwrap();
            }
            _ => q.mark_needs_review(&id, "receipt lost", &now).unwrap(),
        }
        check(&id, 1, ORIGIN, &now, CancelRefusal::Attempted);
    }
    // A background task waits on it: it would never wake again.
    let task = queued(&q, "task", &now);
    db.conn()
        .execute(
            "INSERT INTO task_approvals(task_id, approval_id, plan_version, step_id, created_at) VALUES('t1', ?1, 1, 's1', ?2)",
            params![task, to_rfc3339(&now)],
        )
        .unwrap();
    check(&task, 1, ORIGIN, &now, CancelRefusal::TaskBound);
}

#[test]
fn an_old_version_says_which_one_is_current() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = queued(&q, "a", &now);
    let a2 = revised(&q, &a, 1, proposal("a2", 150), &now);
    let a3 = revised(&q, &a2, 2, proposal("a3", 120), &now);
    for old in [&a, &a2] {
        assert!(q.closed_by_proposer(old, &now).unwrap().unwrap().contains(&a3), "{old}");
    }
    assert_eq!(q.closed_by_proposer(&a3, &now).unwrap(), None);
    q.cancel_proposal(&a3, 3, ORIGIN, TURN, &now).unwrap();
    assert!(q.closed_by_proposer(&a3, &now).unwrap().unwrap().contains("取消"));
}

#[test]
fn a_cancellation_that_cannot_commit_leaves_the_proposal_pending() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let a = queued(&q, "a", &now);
    let failed: Result<()> = db.transaction(|_| {
        assert_eq!(q.cancel_proposal(&a, 1, ORIGIN, TURN, &now)?, Cancelled::Done);
        Err(Error::Invalid("crash before commit".into()))
    });
    assert!(failed.is_err());
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Pending);
    assert_eq!(q.cancellation_of(&a).unwrap(), None);
    assert_eq!(audits(&db, "approval_cancelled"), 0);
    assert_eq!(q.cancel_proposal(&a, 1, ORIGIN, TURN, &now).unwrap(), Cancelled::Done);
}

type Rival = fn(&ApprovalQueue, usize, &str, &Timestamp) -> bool;

#[test]
fn a_cancellation_and_a_rival_writer_never_both_succeed() {
    let rivals: [(&str, Rival); 4] = [
        ("approve", |q, _, id, now| q.decide(id, true, "ok", now).is_ok()),
        ("reject", |q, _, id, now| q.decide(id, false, "no", now).is_ok()),
        ("invalidate", |q, _, id, now| q.invalidate(id, "moved on", now).is_ok()),
        ("revise", |q, i, id, now| {
            matches!(revise(q, id, 1, proposal(&format!("rev-{i}"), 150), now), Revised::Created { .. })
        }),
    ];
    for (name, rival) in rivals {
        let dir = std::env::temp_dir().join(hatch_core::ids::random_id("proposals-race"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hatch.db");
        let ids: Vec<String> = {
            let db = Db::open(&path).unwrap();
            let q = ApprovalQueue::new(&db);
            let now = hatch_core::time::now();
            (0..60).map(|i| queued(&q, &format!("race-{i}"), &now)).collect()
        };
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let run = |op: Rival| {
            let (path, ids, start) = (path.clone(), ids.clone(), start.clone());
            std::thread::spawn(move || {
                let db = Db::open(&path).unwrap();
                let q = ApprovalQueue::new(&db);
                let now = hatch_core::time::now();
                start.wait();
                ids.iter().enumerate().map(|(i, id)| op(&q, i, id, &now)).collect::<Vec<bool>>()
            })
        };
        let cancel = run(|q, _, id, now| q.cancel_proposal(id, 1, ORIGIN, TURN, now).unwrap() == Cancelled::Done);
        let other = run(rival);
        let (cancelled, other) = (cancel.join().unwrap(), other.join().unwrap());
        let db = Db::open(&path).unwrap();
        let q = ApprovalQueue::new(&db);
        for (i, id) in ids.iter().enumerate() {
            assert_ne!(cancelled[i], other[i], "{name}: exactly one wins {id}");
            assert_eq!(q.cancellation_of(id).unwrap().is_some(), cancelled[i], "{name}: {id}");
            if cancelled[i] {
                assert_eq!(q.get(id).unwrap().status, ApprovalStatus::Invalidated, "{name}: {id}");
                assert_eq!(q.successor_of(id).unwrap(), None, "{name}: {id}");
            }
        }
        assert_eq!(audits(&db, "approval_cancelled"), cancelled.iter().filter(|c| **c).count(), "{name}");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
