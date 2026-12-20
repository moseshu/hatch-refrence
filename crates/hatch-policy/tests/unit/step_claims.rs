use super::*;
use crate::action::ActionClass;
use crate::approvals::{ApprovalStatus, NewApproval};
use chrono::Duration;
use serde_json::json;

fn plan(db: &Db, id: &str, status: &str, version: i64) {
    let now = to_rfc3339(&hatch_core::time::now());
    db.conn()
        .execute(
            "INSERT OR REPLACE INTO plans(id,task,status,version,created_at,updated_at) VALUES(?1,'t',?2,?3,?4,?4)",
            params![id, status, version, now],
        )
        .unwrap();
}

fn approval(db: &Db, key: &str) -> String {
    let now = hatch_core::time::now();
    let a = NewApproval {
        turn_id: String::new(),
        idempotency_key: key.into(),
        kind: "ledger_record".into(),
        class: ActionClass::WriteFile,
        title: "record".into(),
        preview: "record a row".into(),
        payload: json!({"row": 1}),
        reasons: vec!["default".into()],
        origin: "test".into(),
        ttl: Duration::hours(1),
    };
    ApprovalQueue::new(db)
        .submit(&a, &now)
        .unwrap()
        .id()
        .to_string()
}

fn steps(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

fn take(db: &Db, cands: &[&str], exec: &str) -> Claim {
    StepClaims::new(db)
        .claim(
            "plan:p1",
            1,
            &steps(cands),
            exec,
            "digest",
            "chat:s",
            &hatch_core::time::now(),
        )
        .unwrap()
}

#[test]
fn a_step_is_claimed_once() {
    let db = Db::open_in_memory().unwrap();
    plan(&db, "p1", "approved", 1);
    assert_eq!(take(&db, &["s1"], "e1"), Claim::Taken("s1".into()));
    match take(&db, &["s1"], "e2") {
        Claim::Held(h) => {
            assert_eq!(h.step_id, "s1");
            assert_eq!(h.execution_id, "e1");
            assert_eq!(h.status, ClaimStatus::Claimed);
        }
        other => panic!("expected held, got {other:?}"),
    }
}

/// Two steps authorizing the same call are two operations, taken in plan
/// order; but the second identical call is the next one only once the
/// first is known to have taken effect. While the first waits, runs or is
/// unknown, the same call again is that operation (a retry), never the
/// next step.
#[test]
fn identical_steps_are_claimed_in_plan_order() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    assert_eq!(take(&db, &["s1", "s2"], "e1"), Claim::Taken("s1".into()));
    assert!(
        matches!(take(&db, &["s1", "s2"], "e2"), Claim::Held(h) if h.step_id == "s1" && h.execution_id == "e1")
    );
    claims.unknown("e1", None, &now).unwrap();
    assert!(
        matches!(take(&db, &["s1", "s2"], "e2"), Claim::Held(h) if h.step_id == "s1" && h.status == ClaimStatus::Unknown)
    );
    let a = approval(&db, "k1");
    claims.reconciled("e1", true, &now).unwrap();
    assert_eq!(take(&db, &["s1", "s2"], "e3"), Claim::Taken("s2".into()));
    claims.awaiting("e3", &a, &now).unwrap();
    assert!(
        matches!(take(&db, &["s1", "s2"], "e4"), Claim::Held(h) if h.step_id == "s2" && h.approval_id == a)
    );
}

/// A call with other arguments is another operation: an earlier step
/// whose effect is unknown does not hold it.
#[test]
fn a_call_with_other_arguments_is_not_a_retry() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    take(&db, &["s1"], "e1");
    claims.unknown("e1", None, &now).unwrap();
    let other = claims
        .claim("plan:p1", 1, &steps(&["s1", "s2"]), "e2", "other", "chat:s", &now)
        .unwrap();
    assert_eq!(other, Claim::Taken("s2".into()));
}

/// The same call again (same owner, same call id) is a replay of the
/// operation it took, even after that took effect; a new call from the
/// same owner, or the same call id from another owner, is not.
#[test]
fn the_same_call_again_is_a_replay_not_the_next_step() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    let call = |exec: &str, owner: &str, call_ref: &str| {
        claims
            .claim_call("plan:p1", 1, &steps(&["s1", "s2", "s3"]), exec, "digest", owner, call_ref, &now)
            .unwrap()
    };
    assert_eq!(call("e1", "chat:s", "c1"), Claim::Taken("s1".into()));
    claims.done("e1", None, &now).unwrap();
    assert!(
        matches!(call("e2", "chat:s", "c1"), Claim::Held(h) if h.step_id == "s1" && h.status == ClaimStatus::Done)
    );
    assert_eq!(call("e3", "chat:s", "c2"), Claim::Taken("s2".into()));
    claims.done("e3", None, &now).unwrap();
    assert_eq!(call("e4", "chat:t", "c1"), Claim::Taken("s3".into()));
    assert_eq!(claims.by_execution("e1").unwrap().unwrap().call_ref, "c1");
}

/// Eighth audit P0-1: when a free step precedes a step that already
/// holds the same operation (e.g. `s2` ran, then `s1` was replanned to
/// the same payload), both a replay of the done call and a retry while
/// `s2` is unknown must return `s2` without taking `s1`. A genuinely new
/// call after `s2` succeeded still takes `s1`.
#[test]
fn an_earlier_free_step_does_not_hide_a_later_matching_operation() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    let call = |cands: &[&str], exec: &str, owner: &str, call_ref: &str| {
        claims
            .claim_call("plan:p1", 1, &steps(cands), exec, "digest", owner, call_ref, &now)
            .unwrap()
    };

    // Done operation at s2, free matching step s1 in front of it.
    assert_eq!(call(&["s2"], "e2", "chat:s", "c1"), Claim::Taken("s2".into()));
    claims.done("e2", None, &now).unwrap();
    assert!(
        matches!(call(&["s1", "s2"], "e_replay", "chat:s", "c1"), Claim::Held(h) if h.step_id == "s2" && h.status == ClaimStatus::Done)
    );
    assert!(claims.step("plan:p1", 1, "s1").unwrap().is_none());

    // A new independent call takes s1.
    assert_eq!(call(&["s1", "s2"], "e_new", "chat:s", "c2"), Claim::Taken("s1".into()));

    // Unknown operation at s2, free matching step s1 in front of it.
    let db2 = Db::open_in_memory().unwrap();
    let claims2 = StepClaims::new(&db2);
    plan(&db2, "p1", "approved", 1);
    assert_eq!(
        claims2
            .claim_call("plan:p1", 1, &steps(&["s2"]), "e2", "digest", "chat:s", "c1", &now)
            .unwrap(),
        Claim::Taken("s2".into())
    );
    claims2.unknown("e2", None, &now).unwrap();
    let retry = claims2
        .claim_call("plan:p1", 1, &steps(&["s1", "s2"]), "e_retry", "digest", "chat:other", "c2", &now)
        .unwrap();
    assert!(matches!(retry, Claim::Held(h) if h.step_id == "s2" && h.status == ClaimStatus::Unknown));
    assert!(claims2.step("plan:p1", 1, "s1").unwrap().is_none());
}

#[test]
fn a_claim_with_no_candidate_step_is_an_error() {
    let db = Db::open_in_memory().unwrap();
    plan(&db, "p1", "approved", 1);
    let r = StepClaims::new(&db).claim("plan:p1", 1, &[], "e1", "d", "o", &hatch_core::time::now());
    assert!(r.is_err());
}

#[test]
fn a_plan_that_changed_since_it_was_bound_authorizes_no_claim() {
    let db = Db::open_in_memory().unwrap();
    assert!(matches!(take(&db, &["s1"], "e1"), Claim::Stale(w) if w.contains("no longer exists")));
    plan(&db, "p1", "needs_reapproval", 1);
    assert!(
        matches!(take(&db, &["s1"], "e1"), Claim::Stale(w) if w.contains("no longer approved"))
    );
    plan(&db, "p1", "approved", 2);
    assert!(matches!(take(&db, &["s1"], "e1"), Claim::Stale(w) if w.contains("version")));
    plan(&db, "p1", "executing", 1);
    assert_eq!(take(&db, &["s1"], "e1"), Claim::Taken("s1".into()));
}

#[test]
fn only_an_execution_that_ran_nothing_frees_its_step() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    take(&db, &["s1"], "e1");
    claims.release("e1").unwrap();
    assert_eq!(take(&db, &["s1"], "e2"), Claim::Taken("s1".into()));
    claims.done("e2", None, &now).unwrap();
    // A done step is never released again.
    claims.release("e2").unwrap();
    assert!(matches!(take(&db, &["s1"], "e3"), Claim::Held(h) if h.status == ClaimStatus::Done));
    take(&db, &["s2"], "e4");
    claims.unknown("e4", None, &now).unwrap();
    claims.release("e4").unwrap();
    assert!(matches!(take(&db, &["s2"], "e5"), Claim::Held(h) if h.status == ClaimStatus::Unknown));
}

#[test]
fn a_step_waiting_on_an_approval_frees_when_the_approval_ends_without_running() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    plan(&db, "p1", "approved", 1);
    let a = approval(&db, "k1");
    take(&db, &["s1"], "e1");
    StepClaims::new(&db).awaiting("e1", &a, &now).unwrap();
    assert!(matches!(take(&db, &["s1"], "e2"), Claim::Held(h) if h.approval_id == a));
    ApprovalQueue::new(&db)
        .decide(&a, false, "no", &now)
        .unwrap();
    assert_eq!(take(&db, &["s1"], "e2"), Claim::Taken("s1".into()));
}

#[test]
fn an_approval_loses_its_basis_when_the_plan_changes() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    let a = approval(&db, "k1");
    take(&db, &["s1"], "e1");
    claims.awaiting("e1", &a, &now).unwrap();
    assert_eq!(claims.stale_basis(&a).unwrap(), None);
    plan(&db, "p1", "needs_reapproval", 1);
    assert!(claims
        .stale_basis(&a)
        .unwrap()
        .unwrap()
        .contains("no longer approved"));
    plan(&db, "p1", "approved", 2);
    assert!(claims.stale_basis(&a).unwrap().unwrap().contains("version"));
    // An approval proposed outside any plan step keeps its basis.
    let free = approval(&db, "k2");
    assert_eq!(claims.stale_basis(&free).unwrap(), None);
}

/// A claim is taken under the plan's approved snapshot: once the plan is
/// approved again with other steps, an approval proposed under the old
/// snapshot has no authority, even at the same version.
#[test]
fn an_approval_loses_its_basis_when_the_plan_is_approved_again_with_other_steps() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    db.conn()
        .execute("UPDATE plans SET approved_hash='h1' WHERE id='p1'", [])
        .unwrap();
    let a = approval(&db, "k1");
    take(&db, &["s1"], "e1");
    claims.awaiting("e1", &a, &now).unwrap();
    assert_eq!(claims.by_execution("e1").unwrap().unwrap().basis, "h1");
    assert_eq!(claims.stale_basis(&a).unwrap(), None);
    db.conn()
        .execute("UPDATE plans SET approved_hash='h2' WHERE id='p1'", [])
        .unwrap();
    assert!(claims
        .stale_basis(&a)
        .unwrap()
        .unwrap()
        .contains("approved again"));
    assert!(void_if_stale(&db, &a, &now).unwrap().is_some());
    assert_eq!(
        ApprovalQueue::new(&db).get(&a).unwrap().status,
        ApprovalStatus::Invalidated
    );
}

/// The seventh audit's P0-2, at the store: a new plan version keeps the
/// operation of every step it does not change, under its own identity
/// (the same execution and approval, not a copy), whether it took effect,
/// is running, or is unknown. An approval still waiting is voided instead:
/// it was consented to under the old version.
#[test]
fn a_new_version_keeps_each_unchanged_steps_operation() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    let q = ApprovalQueue::new(&db);
    plan(&db, "p1", "approved", 1);
    take(&db, &["s1"], "e1");
    claims.done("e1", None, &now).unwrap();
    take(&db, &["s2"], "e2");
    claims.unknown("e2", None, &now).unwrap();
    take(&db, &["s3"], "e3");
    let a = approval(&db, "k4");
    take(&db, &["s4"], "e4");
    claims.awaiting("e4", &a, &now).unwrap();
    // The caller commits v2, changing only s5 (never claimed).
    plan(&db, "p1", "pending_approval", 2);
    let out = claims
        .advance("plan:p1", 1, 2, &steps(&["s5"]), &now)
        .unwrap();
    assert_eq!(out.carried, steps(&["s1", "s2", "s3"]));
    assert_eq!(out.voided, vec![a.clone()]);
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Invalidated);
    let at = |v: i64, s: &str| claims.step("plan:p1", v, s).unwrap();
    for (s, exec, status) in [
        ("s1", "e1", ClaimStatus::Done),
        ("s2", "e2", ClaimStatus::Unknown),
        ("s3", "e3", ClaimStatus::Claimed),
    ] {
        let moved = at(2, s).unwrap_or_else(|| panic!("{s} not carried"));
        assert_eq!((moved.execution_id.as_str(), moved.status), (exec, status));
        assert!(at(1, s).is_none(), "{s} was copied, not moved");
    }
    assert_eq!(claims.effective_step("plan:p1", 2, "s4").unwrap(), None);
    // Under the new version, the same call finds each operation.
    plan(&db, "p1", "approved", 2);
    let again = |s: &str, exec: &str| {
        claims
            .claim("plan:p1", 2, &steps(&[s]), exec, "digest", "chat:t", &now)
            .unwrap()
    };
    assert!(matches!(again("s1", "e9"), Claim::Held(h) if h.execution_id == "e1"));
    assert!(matches!(again("s2", "e9"), Claim::Held(h) if h.execution_id == "e2"));
    assert!(matches!(again("s3", "e9"), Claim::Held(h) if h.execution_id == "e3"));
    assert_eq!(again("s4", "e9"), Claim::Taken("s4".into()));
}

/// A changed step whose old effect is running or unknown is refused, and
/// nothing moves (not even an approval voided earlier in the same pass);
/// a changed step that took effect is carried out afresh under the new
/// version.
#[test]
fn a_changed_step_with_an_unsettled_effect_is_refused_and_nothing_moves() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    let q = ApprovalQueue::new(&db);
    plan(&db, "p1", "approved", 1);
    let a = approval(&db, "k1");
    take(&db, &["s1"], "e1");
    claims.awaiting("e1", &a, &now).unwrap();
    take(&db, &["s2"], "e2");
    claims.done("e2", None, &now).unwrap();
    take(&db, &["s3"], "e3");
    claims.unknown("e3", None, &now).unwrap();
    take(&db, &["s4"], "e4");
    plan(&db, "p1", "pending_approval", 2);
    for changed in [&["s3"][..], &["s4"][..]] {
        let err = claims
            .advance("plan:p1", 1, 2, &steps(changed), &now)
            .unwrap_err();
        assert!(err.to_string().contains(changed[0]), "{err}");
        assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Pending);
        for s in ["s1", "s2", "s3", "s4"] {
            assert!(claims.step("plan:p1", 1, s).unwrap().is_some(), "{s} moved");
            assert!(claims.step("plan:p1", 2, s).unwrap().is_none(), "{s} moved");
        }
    }
    let out = claims
        .advance("plan:p1", 1, 2, &steps(&["s2"]), &now)
        .unwrap();
    assert_eq!(out.carried, steps(&["s3", "s4"]));
    assert!(claims.step("plan:p1", 2, "s2").unwrap().is_none());
    assert_eq!(
        claims.step("plan:p1", 1, "s2").unwrap().map(|c| c.status),
        Some(ClaimStatus::Done)
    );
}

#[test]
fn approving_after_the_plan_was_flagged_invalidates_the_approval() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    plan(&db, "p1", "approved", 1);
    let a = approval(&db, "k1");
    take(&db, &["s1"], "e1");
    StepClaims::new(&db).awaiting("e1", &a, &now).unwrap();
    plan(&db, "p1", "needs_reapproval", 1);
    let q = ApprovalQueue::new(&db);
    assert_eq!(
        q.decide(&a, true, "ok", &now).unwrap(),
        ApprovalStatus::Invalidated
    );
    // The step went back to the plan: a re-approved plan can claim it.
    plan(&db, "p1", "approved", 1);
    assert_eq!(take(&db, &["s1"], "e2"), Claim::Taken("s1".into()));
}

#[test]
fn an_approved_approval_is_voided_before_its_effect_once_the_plan_changes() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    plan(&db, "p1", "approved", 1);
    let a = approval(&db, "k1");
    take(&db, &["s1"], "e1");
    StepClaims::new(&db).awaiting("e1", &a, &now).unwrap();
    let q = ApprovalQueue::new(&db);
    assert_eq!(
        q.decide(&a, true, "ok", &now).unwrap(),
        ApprovalStatus::Approved
    );
    assert_eq!(void_if_stale(&db, &a, &now).unwrap(), None);
    plan(&db, "p1", "approved", 2);
    assert!(void_if_stale(&db, &a, &now).unwrap().is_some());
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Invalidated);
    assert_eq!(
        StepClaims::new(&db).effective_step("plan:p1", 2, "s1").unwrap(),
        None
    );
    assert_eq!(
        StepClaims::new(&db).effective_step("plan:p1", 1, "s1").unwrap(),
        None,
        "a voided approval holds no step"
    );
}

#[test]
fn a_claim_settles_by_what_its_approval_did() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    let q = ApprovalQueue::new(&db);
    let ledger = crate::ledger::ActionLedger::new(&db);
    plan(&db, "p1", "approved", 1);
    let held = |key: &str, exec: &str, step: &str| {
        let a = approval(&db, key);
        assert_eq!(take(&db, &[step], exec), Claim::Taken(step.into()));
        claims.awaiting(exec, &a, &now).unwrap();
        q.decide(&a, true, "ok", &now).unwrap();
        a
    };
    // Ran and succeeded: done.
    let a = held("k1", "e1", "s1");
    ledger.begin("k1", "ledger_record", &now).unwrap();
    ledger.complete("k1", "ok", &now).unwrap();
    q.mark_executed(&a, "ok", &now).unwrap();
    claims.settle_from_approval(&a, &now).unwrap();
    assert_eq!(
        claims.for_approval(&a).unwrap().unwrap().status,
        ClaimStatus::Done
    );
    // Ran and replied with an error: no proof nothing changed.
    let a = held("k2", "e2", "s2");
    ledger.begin("k2", "ledger_record", &now).unwrap();
    ledger
        .reported_error("k2", r#"{"isError":true}"#, &now)
        .unwrap();
    q.mark_executed(&a, "err", &now).unwrap();
    claims.settle_from_approval(&a, &now).unwrap();
    assert_eq!(
        claims.for_approval(&a).unwrap().unwrap().status,
        ClaimStatus::Unknown
    );
    // Failed before any attempt was recorded: the step is free again.
    let a = held("k3", "e3", "s3");
    q.mark_failed(&a, "no executor configured", &now).unwrap();
    claims.settle_from_approval(&a, &now).unwrap();
    // The claim keeps the approval that ended it, as the record of why;
    // it holds nothing.
    assert!(claims.for_approval(&a).unwrap().is_some());
    assert_eq!(claims.effective_step("plan:p1", 1, "s3").unwrap(), None);
    assert_eq!(take(&db, &["s3"], "e4"), Claim::Taken("s3".into()));
}

#[test]
fn a_claim_is_bound_to_its_approval_in_the_transaction_that_inserts_it() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    // Bound and inserted together, the approval carries the plan basis.
    let bound = ApprovalQueue::id_for_key("k2");
    take(&db, &["s2"], "e3");
    take(&db, &["s5"], "e5");
    let id = db
        .transaction(|_| {
            assert!(claims.bind_approval("e3", &bound, &now)?);
            Ok(approval(&db, "k2"))
        })
        .unwrap();
    assert_eq!(id, bound);
    plan(&db, "p1", "needs_reapproval", 1);
    assert!(claims.stale_basis(&bound).unwrap().is_some());
    // A plan that no longer authorizes the step refuses the binding, so
    // the approval is not inserted either.
    let refused = db.transaction(|_| {
        claims.bind_approval("e5", &ApprovalQueue::id_for_key("k5"), &now)?;
        Ok(approval(&db, "k5"))
    });
    assert!(matches!(refused, Err(Error::Denied(_))), "{refused:?}");
    assert!(ApprovalQueue::new(&db).by_key("k5").unwrap().is_none());
    // One approval never holds two steps.
    plan(&db, "p1", "approved", 1);
    take(&db, &["s4"], "e4");
    assert!(!claims.bind_approval("e4", &bound, &now).unwrap());
}

/// The interleaving from the fifth audit: an execution bound its step to
/// an approval id, another execution tried the same step before the
/// approval row existed. A missing approval proves nothing ran, so the
/// step stays held; only a reconciliation frees it.
#[test]
fn a_step_bound_to_a_missing_approval_stays_held_until_reconciled() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    take(&db, &["s1"], "e1");
    let id = ApprovalQueue::id_for_key("k1");
    assert!(claims.bind_approval("e1", &id, &now).unwrap());
    assert!(matches!(take(&db, &["s1"], "e2"), Claim::Held(h) if h.execution_id == "e1"));
    let listed = claims.unsettled().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].execution_id, "e1");
    assert!(claims.interrupted("e1", &now).unwrap());
    assert!(claims.reconciled("e1", false, &now).unwrap());
    assert_eq!(take(&db, &["s1"], "e2"), Claim::Taken("s1".into()));
}

#[test]
fn every_reader_sees_a_step_as_its_approval_left_it() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    let q = ApprovalQueue::new(&db);
    plan(&db, "p1", "approved", 1);
    let a = approval(&db, "k1");
    take(&db, &["s1"], "e1");
    claims.awaiting("e1", &a, &now).unwrap();
    let b = approval(&db, "k2");
    take(&db, &["s2"], "e2");
    claims.awaiting("e2", &b, &now).unwrap();
    // Decided without settling the claims (another process, a lost
    // update): the stored status lags, the approval decides.
    db.conn()
        .execute(
            "UPDATE approvals SET status='rejected' WHERE id=?1",
            params![a],
        )
        .unwrap();
    q.decide(&b, true, "ok", &now).unwrap();
    let ledger = crate::ledger::ActionLedger::new(&db);
    ledger.begin("k2", "ledger_record", &now).unwrap();
    ledger.complete("k2", "ok", &now).unwrap();
    db.conn()
        .execute(
            "UPDATE approvals SET status='executed' WHERE id=?1",
            params![b],
        )
        .unwrap();
    assert_eq!(
        claims.step("plan:p1", 1, "s1").unwrap().unwrap().status,
        ClaimStatus::Awaiting
    );
    assert_eq!(claims.effective_step("plan:p1", 1, "s1").unwrap(), None);
    assert_eq!(
        claims
            .effective_step("plan:p1", 1, "s2")
            .unwrap()
            .unwrap()
            .status,
        ClaimStatus::Done
    );
    let p = claims.progress("plan:p1", 1).unwrap();
    assert_eq!(
        p.iter()
            .map(|c| (c.step_id.as_str(), c.status))
            .collect::<Vec<_>>(),
        [("s2", ClaimStatus::Done)]
    );
    assert!(matches!(take(&db, &["s2"], "e3"), Claim::Held(h) if h.status == ClaimStatus::Done));
}

/// An approval whose attempt is uncertain, held by plan step `step`.
fn uncertain(db: &Db, key: &str, exec: &str, step: &str) -> String {
    let now = hatch_core::time::now();
    let claims = StepClaims::new(db);
    let q = ApprovalQueue::new(db);
    let ledger = crate::ledger::ActionLedger::new(db);
    let a = approval(db, key);
    assert_eq!(take(db, &[step], exec), Claim::Taken(step.into()));
    claims.awaiting(exec, &a, &now).unwrap();
    q.decide(&a, true, "ok", &now).unwrap();
    ledger.begin(key, "ledger_record", &now).unwrap();
    ledger.reported_error(key, "partial", &now).unwrap();
    q.mark_failed(&a, "partial", &now).unwrap();
    claims.settle_from_approval(&a, &now).unwrap();
    assert_eq!(
        claims.for_approval(&a).unwrap().unwrap().status,
        ClaimStatus::Unknown
    );
    a
}

#[test]
fn reconciling_an_approval_as_not_applied_frees_its_unknown_step() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    plan(&db, "p1", "approved", 1);
    let q = ApprovalQueue::new(&db);
    let a = uncertain(&db, "k1", "e1", "s1");
    // An ordinary release never frees a step with an unknown outcome.
    StepClaims::new(&db).release("e1").unwrap();
    assert!(matches!(take(&db, &["s1"], "e2"), Claim::Held(_)));
    assert_eq!(
        q.reconcile(&a, false, "checked", &now).unwrap(),
        crate::reconciliation::Reconciled::Settled
    );
    assert!(StepClaims::new(&db).for_approval(&a).unwrap().is_none());
    assert_eq!(take(&db, &["s1"], "e2"), Claim::Taken("s1".into()));
    let b = uncertain(&db, "k2", "e3", "s2");
    q.reconcile(&b, true, "seen", &now).unwrap();
    assert_eq!(
        StepClaims::new(&db)
            .for_approval(&b)
            .unwrap()
            .unwrap()
            .status,
        ClaimStatus::Done
    );
}

#[test]
fn a_reconciliation_is_made_once_and_never_contradicted() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    plan(&db, "p1", "approved", 1);
    let q = ApprovalQueue::new(&db);
    let a = uncertain(&db, "k1", "e1", "s1");
    q.reconcile(&a, true, "seen", &now).unwrap();
    assert_eq!(
        q.reconcile(&a, true, "seen again", &now).unwrap(),
        crate::reconciliation::Reconciled::AlreadySettled
    );
    assert!(matches!(
        q.reconcile(&a, false, "no", &now),
        Err(Error::Invalid(_))
    ));
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Executed);
    // Two accounts arriving together: whichever commits first stands.
    let b = uncertain(&db, "k2", "e2", "s2");
    let (x, y) = std::thread::scope(|s| {
        let x = s.spawn(|| q.reconcile(&b, true, "x", &now));
        let y = s.spawn(|| q.reconcile(&b, false, "y", &now));
        (x.join().unwrap(), y.join().unwrap())
    });
    assert!(x.is_ok() != y.is_ok(), "{x:?} {y:?}");
    let applied = x.is_ok();
    let status = q.get(&b).unwrap().status;
    assert_eq!(status == ApprovalStatus::Executed, applied);
}

/// The fifth audit's fault injection: storage fails part-way through a
/// reconciliation. Nothing it changed survives, and the same account can
/// be given again.
#[test]
fn an_interrupted_reconciliation_changes_nothing() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    plan(&db, "p1", "approved", 1);
    let q = ApprovalQueue::new(&db);
    let a = uncertain(&db, "k1", "e1", "s1");
    db.conn()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_reconcile BEFORE INSERT ON audit \
             WHEN NEW.event = 'approval_reconciled' \
             BEGIN SELECT RAISE(ABORT, 'storage interrupted'); END;",
        )
        .unwrap();
    assert!(q.reconcile(&a, true, "seen", &now).is_err());
    let ledger = crate::ledger::ActionLedger::new(&db);
    assert_eq!(
        ledger.status("k1").unwrap().as_deref(),
        Some(crate::ledger::REPORTED_ERROR)
    );
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Failed);
    assert_eq!(
        q.effect(&a).unwrap(),
        crate::approvals::ActionEffect::Uncertain
    );
    assert_eq!(
        StepClaims::new(&db)
            .for_approval(&a)
            .unwrap()
            .unwrap()
            .status,
        ClaimStatus::Unknown
    );
    db.conn()
        .execute_batch("DROP TRIGGER fail_reconcile")
        .unwrap();
    assert_eq!(
        q.reconcile(&a, true, "seen", &now).unwrap(),
        crate::reconciliation::Reconciled::Settled
    );
    assert_eq!(
        q.effect(&a).unwrap(),
        crate::approvals::ActionEffect::Applied
    );
}

#[test]
fn reconciling_an_unknown_step_settles_it() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let claims = StepClaims::new(&db);
    plan(&db, "p1", "approved", 1);
    take(&db, &["s1"], "e1");
    // A running execution is not reconciled until it is known to be gone.
    assert!(!claims.reconciled("e1", false, &now).unwrap());
    assert!(claims.interrupted("e1", &now).unwrap());
    assert!(claims.reconciled("e1", false, &now).unwrap());
    assert_eq!(take(&db, &["s1"], "e2"), Claim::Taken("s1".into()));
    claims.unknown("e2", None, &now).unwrap();
    assert!(claims.reconciled("e2", true, &now).unwrap());
    let p = claims.progress("plan:p1", 1).unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(
        (p[0].step_id.as_str(), p[0].status),
        ("s1", ClaimStatus::Done)
    );
}

/// The intent record of a direct operation, in `phase` (`None`: gone).
fn direct_operation(db: &Db, key: &str, phase: Option<&str>) {
    let c = db.conn();
    c.execute(
        "DELETE FROM verification_runs WHERE version=0 AND step_id=?1",
        params![key],
    )
    .unwrap();
    if let Some(phase) = phase {
        c.execute(
            "INSERT INTO verification_runs(owner,version,step_id,contract,mode,phase,updated_at) \
             VALUES('chat:s',0,?1,'{}','off',?2,?3)",
            params![key, phase, to_rfc3339(&hatch_core::time::now())],
        )
        .unwrap();
    }
}

#[test]
fn a_blocked_step_follows_the_operation_it_waits_on() {
    let db = Db::open_in_memory().unwrap();
    plan(&db, "p1", "approved", 1);
    let claims = StepClaims::new(&db);
    let now = hatch_core::time::now();
    direct_operation(&db, "direct:effect_a", Some("unknown"));
    assert_eq!(take(&db, &["s1"], "e1"), Claim::Taken("s1".into()));
    claims.blocked("e1", "direct:effect_a", &now).unwrap();
    // Never an attempt of its own, and never freed by a release.
    assert!(claims.unsettled().unwrap().is_empty());
    claims.release("e1").unwrap();
    let held = claims.effective_step("plan:p1", 1, "s1").unwrap().unwrap();
    assert_eq!(
        (held.status, held.blocked_by.as_str()),
        (ClaimStatus::Blocked, "direct:effect_a")
    );
    assert_eq!(
        claims.blocked_steps().unwrap(),
        vec![(held.clone(), Blocker::Unsettled)]
    );
    // The same call again is the same blocked operation, not the step anew.
    assert!(matches!(take(&db, &["s1"], "e2"), Claim::Held(h) if h.execution_id == "e1"));
    // It took effect: the step stays blocked.
    direct_operation(&db, "direct:effect_a", Some("executed"));
    assert_eq!(claims.blocked_steps().unwrap()[0].1, Blocker::Applied);
    assert!(claims.effective_step("plan:p1", 1, "s1").unwrap().is_some());
    assert!(matches!(take(&db, &["s1"], "e2"), Claim::Held(_)));
    // It is gone (it did not take effect): the step is free to claim.
    direct_operation(&db, "direct:effect_a", None);
    assert!(claims.effective_step("plan:p1", 1, "s1").unwrap().is_none());
    assert!(claims.blocked_steps().unwrap().is_empty());
    assert_eq!(take(&db, &["s1"], "e3"), Claim::Taken("s1".into()));
    assert!(claims.by_execution("e3").unwrap().unwrap().blocked_by.is_empty());
}

#[test]
fn only_a_claim_just_taken_is_blocked_and_only_a_blocked_one_covered() {
    let db = Db::open_in_memory().unwrap();
    plan(&db, "p1", "approved", 1);
    let claims = StepClaims::new(&db);
    let now = hatch_core::time::now();
    assert!(claims.blocked("nobody", "direct:effect_a", &now).is_err());
    assert_eq!(take(&db, &["s1"], "e1"), Claim::Taken("s1".into()));
    claims.unknown("e1", None, &now).unwrap();
    assert!(claims.blocked("e1", "direct:effect_a", &now).is_err(), "an attempt became blocked");
    assert!(!claims.covered("e1", &now).unwrap(), "an attempt was covered");
    assert_eq!(take(&db, &["s2"], "e2"), Claim::Taken("s2".into()));
    direct_operation(&db, "direct:effect_b", Some("executed"));
    claims.blocked("e2", "direct:effect_b", &now).unwrap();
    assert!(claims.covered("e2", &now).unwrap());
    let done = claims.by_execution("e2").unwrap().unwrap();
    assert_eq!(
        (done.status, done.blocked_by.as_str()),
        (ClaimStatus::Done, "direct:effect_b")
    );
}

#[test]
fn a_blocked_step_keeps_waiting_in_a_new_version_however_it_changed() {
    for (blocker, changed) in [
        ("unknown", vec![]),
        ("unknown", vec!["s1"]),
        ("executed", vec![]),
        ("executed", vec!["s1"]),
    ] {
        let case = format!("{blocker}, changed={changed:?}");
        let db = Db::open_in_memory().unwrap();
        plan(&db, "p1", "approved", 1);
        let claims = StepClaims::new(&db);
        let now = hatch_core::time::now();
        direct_operation(&db, "direct:effect_a", Some(blocker));
        assert_eq!(take(&db, &["s1"], "e1"), Claim::Taken("s1".into()));
        claims.blocked("e1", "direct:effect_a", &now).unwrap();
        plan(&db, "p1", "approved", 2);
        let moved = claims.advance("plan:p1", 1, 2, &steps(&changed), &now).unwrap();
        assert_eq!(moved.carried, steps(&["s1"]), "{case}");
        let held = claims.effective_step("plan:p1", 2, "s1").unwrap().unwrap();
        assert_eq!((held.status, held.execution_id.as_str()), (ClaimStatus::Blocked, "e1"), "{case}");
        // The same action under the new version is still that operation.
        let again = claims
            .claim("plan:p1", 2, &steps(&["s1"]), "e2", "digest", "chat:t", &now)
            .unwrap();
        assert!(matches!(again, Claim::Held(h) if h.execution_id == "e1"), "{case}");
        // Another action (the step redefined) is not held by it.
        let other = claims
            .claim("plan:p1", 2, &steps(&["s1"]), "e3", "other", "chat:t", &now)
            .unwrap();
        assert_eq!(other, Claim::Taken("s1".into()), "{case}");
    }
}

#[test]
fn a_blocked_step_whose_operation_is_gone_is_left_behind_free() {
    let db = Db::open_in_memory().unwrap();
    plan(&db, "p1", "approved", 1);
    let claims = StepClaims::new(&db);
    let now = hatch_core::time::now();
    direct_operation(&db, "direct:effect_a", Some("unknown"));
    assert_eq!(take(&db, &["s1"], "e1"), Claim::Taken("s1".into()));
    claims.blocked("e1", "direct:effect_a", &now).unwrap();
    direct_operation(&db, "direct:effect_a", None);
    plan(&db, "p1", "approved", 2);
    let moved = claims.advance("plan:p1", 1, 2, &[], &now).unwrap();
    assert!(moved.carried.is_empty(), "{moved:?}");
    assert!(claims.step("plan:p1", 2, "s1").unwrap().is_none());
}
