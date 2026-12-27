//! Which approvals are attempts at one operation, through corrections of
//! corrections and revised versions of either.

use chrono::Duration;
use hatch_core::time::now;
use hatch_policy::{
    ActionClass, ActionLedger, ApprovalQueue, ApprovalStatus, NewApproval, Revised, RevisionRequest,
};
use hatch_store::Db;
use serde_json::json;

const ORIGIN: &str = "chat:s1";
const TURN: &str = "turn-1";

fn proposal(key: &str) -> NewApproval {
    NewApproval {
        idempotency_key: key.into(),
        kind: "connector_call".into(),
        class: ActionClass::ThirdPartyCall,
        title: "reserve".into(),
        preview: key.into(),
        payload: json!({"arguments": {"slot": key}}),
        reasons: vec![],
        origin: ORIGIN.into(),
        turn_id: TURN.into(),
        ttl: Duration::hours(1),
    }
}

fn propose(q: &ApprovalQueue, key: &str, corrects: Option<&str>) -> String {
    let id = q.submit(&proposal(key), &now()).unwrap().id().to_string();
    if let Some(of) = corrects {
        q.record_correction(&id, of, &now()).unwrap();
    }
    id
}

fn attempts(q: &ApprovalQueue, id: &str) -> Vec<String> {
    let mut ids: Vec<String> = q.operation_attempts(id).unwrap().into_iter().map(|a| a.id).collect();
    ids.sort();
    ids
}

#[test]
fn a_revised_correction_stays_an_attempt_at_the_operation() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let first = propose(&q, "a", None);
    let second = propose(&q, "b", Some(&first));
    // Names the correction, not the first attempt.
    let third = propose(&q, "c", Some(&second));
    let other = propose(&q, "other", None);
    let revised = match q
        .revise(
            &RevisionRequest {
                approval_id: second.clone(),
                expected_version: 1,
                request_id: "r1".into(),
                origin: ORIGIN.into(),
                turn_id: TURN.into(),
                action_key: "b2".into(),
                proposal: proposal("b2"),
            },
            &now(),
            &|_, _| true,
        )
        .unwrap()
    {
        Revised::Created { id, .. } => id,
        other => panic!("{other:?}"),
    };
    // Named after its revision, the operation is still the same.
    let fourth = propose(&q, "d", Some(&revised));

    let mut all = vec![first, second, third.clone(), revised.clone(), fourth.clone()];
    all.sort();
    for id in &all {
        assert_eq!(attempts(&q, id), all);
        assert_eq!(q.overtaken(id).unwrap(), None, "waiting ones hold nothing");
    }
    assert_eq!(attempts(&q, &other), [other.clone()]);

    q.decide(&revised, true, "ok", &now()).unwrap();
    assert_eq!(q.overtaken(&third).unwrap(), None, "approved, not attempted");
    let ran = q.get(&revised).unwrap();
    ActionLedger::new(&db).begin(&ran.idempotency_key, &ran.kind, &now()).unwrap();
    assert!(q.overtaken(&third).unwrap().unwrap().contains(&revised), "running");
    q.mark_needs_review(&revised, "no answer", &now()).unwrap();
    assert_eq!(q.get(&revised).unwrap().status, ApprovalStatus::NeedsReview);
    assert!(q.overtaken(&fourth).unwrap().unwrap().contains(&revised), "unknown");
    assert_eq!(q.overtaken(&revised).unwrap(), None, "itself does not count");
    assert_eq!(q.overtaken(&other).unwrap(), None);
}

/// A proposal may not be revised into an action while a correction of that
/// action, on a key of its own, has no answer.
#[test]
fn no_revision_proposes_an_action_whose_correction_is_unsettled() {
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let lose = |id: &str, key: &str| {
        q.decide(id, true, "ok", &now()).unwrap();
        ActionLedger::new(&db).begin(key, "connector_call", &now()).unwrap();
        q.mark_needs_review(id, "unknown", &now()).unwrap();
    };
    let first = propose(&q, "a", None);
    lose(&first, "a");
    q.reconcile(&first, false, "not done", &now()).unwrap();
    let second = propose(&q, "b", Some(&first));
    lose(&second, "b");
    let waiting = propose(&q, "p", None);
    let revise = |request_id: &str| {
        let request = RevisionRequest {
            approval_id: waiting.clone(),
            expected_version: 1,
            request_id: request_id.into(),
            origin: ORIGIN.into(),
            turn_id: TURN.into(),
            action_key: "a".into(),
            proposal: proposal("a#rev-2"),
        };
        q.revise(&request, &now(), &|_, _| true).unwrap()
    };
    assert_eq!(revise("r1"), Revised::Refused(hatch_policy::RevisionRefusal::Unsettled));
    assert_eq!(q.get(&waiting).unwrap().status, ApprovalStatus::Pending);
    q.reconcile(&second, false, "not done", &now()).unwrap();
    assert!(matches!(revise("r2"), Revised::Created { .. }));
}
