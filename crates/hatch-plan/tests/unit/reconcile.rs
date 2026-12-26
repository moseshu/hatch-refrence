use super::*;
use crate::verification::VerificationMode;
use hatch_policy::{ActionLedger, ApprovalStatus, Claim, NewApproval};
use hatch_store::params;
use serde_json::json;

fn now() -> Timestamp {
    hatch_core::time::now()
}

fn db() -> Db {
    let db = Db::open_in_memory().unwrap();
    let t = hatch_core::time::to_rfc3339(&now());
    db.conn()
        .execute(
            "INSERT INTO plans(id,task,status,version,created_at,updated_at) VALUES('p1','t','executing',1,?1,?1)",
            params![t],
        )
        .unwrap();
    db
}

fn take(db: &Db, step: &str, exec: &str) {
    let got = StepClaims::new(db)
        .claim(
            "plan:p1",
            1,
            &[step.to_string()],
            exec,
            "digest",
            "plan:p1",
            &now(),
        )
        .unwrap();
    assert_eq!(got, Claim::Taken(step.into()));
}

/// The dispatch record a plan run leaves for a step it started.
fn dispatch_record(db: &Db, step: &str, phase: &str) {
    db.conn()
        .execute(
            "INSERT INTO verification_runs(owner,version,step_id,contract,mode,phase,updated_at) VALUES('p1',1,?1,'{}','off',?2,'t')",
            params![step, phase],
        )
        .unwrap();
}

fn dispatch_phase(db: &Db, step: &str) -> Option<String> {
    VerificationStore::new(db)
        .get("p1", 1, step)
        .unwrap()
        .map(|r| r.phase)
}

fn status(db: &Db, step: &str) -> Option<ClaimStatus> {
    StepClaims::new(db)
        .step("plan:p1", 1, step)
        .unwrap()
        .map(|c| c.status)
}

/// An action still shown as running is first marked as interrupted.
#[test]
fn a_running_action_names_the_answer_it_takes() {
    let db = db();
    take(&db, "s1", "exec_a");
    let open = unsettled(&db).unwrap();
    assert_eq!(open[0].answer, Some("--interrupted applied|not-applied"));
}

/// A plan run carried a step out directly and its effect is unknown: it
/// keeps no intent record, yet it is listed and reconciled by its
/// execution id like any other action.
#[test]
fn a_step_a_plan_run_left_unknown_is_reconciled_by_its_execution() {
    let db = db();
    take(&db, "s1", "exec_a");
    StepClaims::new(&db)
        .unknown("exec_a", None, &now())
        .unwrap();
    dispatch_record(&db, "s1", "dispatching");
    let open = unsettled(&db).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(
        (open[0].subject.as_str(), open[0].owner.as_str()),
        ("exec_a", "plan:p1")
    );
    assert_eq!(open[0].answer, Some("applied|not-applied"));
    let done = reconcile(&db, "exec_a", None, false, "checked", &now()).unwrap();
    assert_eq!(done, ("exec_a".to_string(), Reconciled::Settled));
    assert_eq!(status(&db, "s1"), None, "the step may be carried out again");
    assert_eq!(
        dispatch_phase(&db, "s1"),
        None,
        "and its dispatch record is cleared"
    );
    assert!(unsettled(&db).unwrap().is_empty());
    // The same account again changes nothing; the opposite is refused.
    assert_eq!(
        reconcile(&db, "exec_a", None, false, "again", &now())
            .unwrap()
            .1,
        Reconciled::AlreadySettled
    );
    assert!(matches!(
        reconcile(&db, "exec_a", None, true, "no", &now()),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn a_running_step_is_declared_interrupted_before_it_is_reconciled() {
    let db = db();
    take(&db, "s1", "exec_b");
    assert!(matches!(
        reconcile(&db, "exec_b", None, true, "seen", &now()),
        Err(Error::Invalid(_))
    ));
    assert_eq!(interrupted(&db, "exec_b", None, &now()).unwrap(), "exec_b");
    assert_eq!(status(&db, "s1"), Some(ClaimStatus::Unknown));
    reconcile(&db, "exec_b", None, true, "seen", &now()).unwrap();
    assert_eq!(status(&db, "s1"), Some(ClaimStatus::Done));
    assert!(interrupted(&db, "exec_b", None, &now()).is_err());
    assert!(matches!(
        reconcile(&db, "exec_nothing", None, true, "?", &now()),
        Err(Error::NotFound(_))
    ));
}

/// A chat turn's direct write under a plan leaves an intent record and a
/// step claim keyed by the same execution: one reconciliation settles both.
#[test]
fn an_intent_and_the_step_it_held_settle_together() {
    let db = db();
    take(&db, "s1", "exec_c");
    StepClaims::new(&db)
        .unknown("exec_c", None, &now())
        .unwrap();
    let key = intent_key("exec_c");
    let store = VerificationStore::new(&db);
    let contract = json!({"tool": "ledger_record", "arguments": {}}).to_string();
    store
        .begin_direct(
            "chat:s",
            &key,
            "ledger_record",
            &json!({}),
            &contract,
            VerificationMode::Off,
            &now(),
        )
        .unwrap();
    store.outcome_unknown("chat:s", &key, &now()).unwrap();
    assert_eq!(unsettled(&db).unwrap().len(), 1, "listed once");
    let (subject, done) = reconcile(&db, &key, None, true, "seen", &now()).unwrap();
    assert_eq!((subject.as_str(), done), ("exec_c", Reconciled::Settled));
    assert!(store.open_direct(None).unwrap().is_empty());
    assert_eq!(status(&db, "s1"), Some(ClaimStatus::Done));
}

/// Storage fails part-way through: every record stays as it was, and the
/// same command can be run again.
#[test]
fn a_reconciliation_that_fails_part_way_changes_nothing() {
    let db = db();
    take(&db, "s1", "exec_d");
    StepClaims::new(&db)
        .unknown("exec_d", None, &now())
        .unwrap();
    dispatch_record(&db, "s1", "dispatching");
    db.conn()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_settle BEFORE INSERT ON audit \
             WHEN NEW.event = 'direct_action_settled' \
             BEGIN SELECT RAISE(ABORT, 'storage interrupted'); END;",
        )
        .unwrap();
    assert!(reconcile(&db, "exec_d", None, false, "checked", &now()).is_err());
    assert_eq!(status(&db, "s1"), Some(ClaimStatus::Unknown));
    assert_eq!(dispatch_phase(&db, "s1").as_deref(), Some("dispatching"));
    assert_eq!(unsettled(&db).unwrap().len(), 1);
    db.conn().execute_batch("DROP TRIGGER fail_settle").unwrap();
    assert_eq!(
        reconcile(&db, "exec_d", None, false, "checked", &now())
            .unwrap()
            .1,
        Reconciled::Settled
    );
    assert_eq!(status(&db, "s1"), None);
}

/// A step carried out through an approval is reconciled on the approval,
/// whether the user names the approval or the execution.
#[test]
fn a_step_held_through_an_approval_is_reconciled_on_the_approval() {
    let db = db();
    let t = now();
    let q = ApprovalQueue::new(&db);
    take(&db, "s1", "exec_e");
    let a = db
        .transaction(|_| {
            StepClaims::new(&db).bind_approval("exec_e", &ApprovalQueue::id_for_key("k1"), &t)?;
            q.submit(
                &NewApproval {
                    turn_id: String::new(),
                    idempotency_key: "k1".into(),
                    kind: "ledger_record".into(),
                    class: hatch_policy::ActionClass::WriteFile,
                    title: "record".into(),
                    preview: "record a row".into(),
                    payload: json!({"row": 1}),
                    reasons: vec![],
                    origin: "plan:p1:v1".into(),
                    ttl: chrono::Duration::hours(1),
                },
                &t,
            )
            .map(|o| o.id().to_string())
        })
        .unwrap();
    q.decide(&a, true, "ok", &t).unwrap();
    let ledger = ActionLedger::new(&db);
    ledger.begin("k1", "ledger_record", &t).unwrap();
    ledger.reported_error("k1", "partial", &t).unwrap();
    q.mark_failed(&a, "partial", &t).unwrap();
    StepClaims::new(&db).settle_from_approval(&a, &t).unwrap();
    dispatch_record(&db, "s1", "waiting");
    let open = unsettled(&db).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].subject, a);
    let (subject, _) = reconcile(&db, "exec_e", None, false, "checked", &t).unwrap();
    assert_eq!(subject, a);
    assert_eq!(q.get(&a).unwrap().status, ApprovalStatus::Failed);
    assert_eq!(status(&db, "s1"), None);
    assert_eq!(dispatch_phase(&db, "s1"), None);
    assert!(interrupted(&db, &a, None, &t).is_err());
}

fn open_intent(db: &Db, execution: &str) -> String {
    let key = intent_key(execution);
    let contract = json!({"tool": "ledger_record", "arguments": {}}).to_string();
    VerificationStore::new(db)
        .begin_direct(
            "chat:s",
            &key,
            "ledger_record",
            &json!({}),
            &contract,
            VerificationMode::Off,
            &now(),
        )
        .unwrap();
    key
}

/// The sixth audit's P1-1: an older build settled the step claim of a
/// direct write but left its intent record running. Reconciling it is
/// refused until the process is declared gone (never "settled" with a
/// record still open), and then settles both.
#[test]
fn a_step_settled_without_its_intent_is_not_reported_settled() {
    let db = db();
    take(&db, "s1", "exec_f");
    StepClaims::new(&db)
        .unknown("exec_f", None, &now())
        .unwrap();
    let key = open_intent(&db, "exec_f");
    let store = VerificationStore::new(&db);
    assert!(matches!(
        reconcile(&db, &key, None, false, "checked", &now()),
        Err(Error::Invalid(_))
    ));
    assert_eq!(status(&db, "s1"), Some(ClaimStatus::Unknown));
    assert_eq!(store.open_direct(None).unwrap()[0].phase, "dispatching");
    interrupted(&db, &key, None, &now()).unwrap();
    assert_eq!(
        reconcile(&db, &key, None, false, "checked", &now())
            .unwrap()
            .1,
        Reconciled::Settled
    );
    assert!(store.open_direct(None).unwrap().is_empty());
    assert_eq!(status(&db, "s1"), None);
    assert!(unsettled(&db).unwrap().is_empty());
}

/// An earlier settlement recorded the account and released the step, but
/// stopped before the intent record: the same account again completes it
/// (and says it was already made); the opposite is still refused.
#[test]
fn the_same_account_again_completes_a_partial_settlement() {
    let db = db();
    take(&db, "s1", "exec_g");
    StepClaims::new(&db)
        .unknown("exec_g", None, &now())
        .unwrap();
    let key = open_intent(&db, "exec_g");
    let store = VerificationStore::new(&db);
    store.outcome_unknown("chat:s", &key, &now()).unwrap();
    hatch_policy::reconciliation::record(&db.conn(), "exec_g", false, "checked", &now()).unwrap();
    assert!(StepClaims::new(&db)
        .reconciled("exec_g", false, &now())
        .unwrap());
    assert_eq!(store.open_direct(None).unwrap().len(), 1);
    assert_eq!(
        reconcile(&db, &key, None, false, "checked", &now())
            .unwrap()
            .1,
        Reconciled::AlreadySettled
    );
    assert!(store.open_direct(None).unwrap().is_empty());
    assert!(unsettled(&db).unwrap().is_empty());
    assert_eq!(
        reconcile(&db, &key, None, false, "checked", &now())
            .unwrap()
            .1,
        Reconciled::AlreadySettled
    );
    assert!(matches!(
        reconcile(&db, &key, None, true, "no", &now()),
        Err(Error::Invalid(_))
    ));
}

/// Recording an unknown outcome on an intent that is not running is an
/// error, so the step it holds is not settled alone.
#[test]
fn an_unknown_outcome_needs_a_running_intent() {
    let db = db();
    let key = open_intent(&db, "exec_h");
    let store = VerificationStore::new(&db);
    store.outcome_unknown("chat:s", &key, &now()).unwrap();
    assert!(store.outcome_unknown("chat:s", &key, &now()).is_err());
    assert!(store
        .outcome_unknown("chat:s", &intent_key("exec_none"), &now())
        .is_err());
}

/// The seventh audit's P1-2: reconciling under an owner that did not carry
/// the action out is refused before anything changes, whichever name is
/// given (the intent key or the execution) and whichever account; the
/// right owner then settles every record at once, and saying it again
/// changes nothing.
#[test]
fn reconciling_under_another_owner_changes_nothing() {
    let db = db();
    let claims = StepClaims::new(&db);
    let got = claims
        .claim(
            "plan:p1",
            1,
            &["s1".to_string()],
            "exec_w",
            "digest",
            "chat:s",
            &now(),
        )
        .unwrap();
    assert_eq!(got, Claim::Taken("s1".into()));
    claims.unknown("exec_w", None, &now()).unwrap();
    let key = open_intent(&db, "exec_w");
    let store = VerificationStore::new(&db);
    store.outcome_unknown("chat:s", &key, &now()).unwrap();
    for name in [key.as_str(), "exec_w"] {
        for applied in [true, false] {
            assert!(
                matches!(
                    reconcile(&db, name, Some("chat:wrong"), applied, "x", &now()),
                    Err(Error::Invalid(m)) if m.contains("chat:wrong")
                ),
                "{name} {applied}"
            );
        }
        assert!(interrupted(&db, name, Some("chat:wrong"), &now()).is_err());
    }
    assert_eq!(status(&db, "s1"), Some(ClaimStatus::Unknown));
    assert_eq!(store.open_direct(None).unwrap().len(), 1);
    assert_eq!(unsettled(&db).unwrap().len(), 1);
    assert_eq!(hatch_policy::reconciliation::decision(&db.conn(), "exec_w").unwrap(), None);

    let (subject, done) = reconcile(&db, &key, Some("chat:s"), false, "checked", &now()).unwrap();
    assert_eq!((subject.as_str(), done), ("exec_w", Reconciled::Settled));
    assert_eq!(status(&db, "s1"), None);
    assert!(store.open_direct(None).unwrap().is_empty());
    assert!(unsettled(&db).unwrap().is_empty());
    assert_eq!(
        reconcile(&db, &key, Some("chat:s"), false, "checked", &now())
            .unwrap()
            .1,
        Reconciled::AlreadySettled
    );
}
