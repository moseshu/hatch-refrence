use super::*;
use crate::dispatch_facts::FailureStage;
use hatch_core::Trust;
use hatch_store::params;

fn approved_plan(db: &Db) {
    let now = hatch_core::time::to_rfc3339(&hatch_core::time::now());
    db.conn()
        .execute(
            "INSERT INTO plans(id,task,status,version,created_at,updated_at) VALUES('p1','t','approved',1,?1,?1)",
            params![now],
        )
        .unwrap();
}

fn scope(step: &str) -> StepScope {
    StepScope {
        scope: hatch_policy::plan_scope("p1"),
        version: 1,
        candidates: vec![step.to_string()],
        arguments_digest: "d".into(),
        owner: "chat:s".into(),
        call_ref: String::new(),
    }
}

fn take(db: &Db, step: &str) -> String {
    let now = hatch_core::time::now();
    match admit(db, Some(&scope(step)), ActionClass::WriteFile, &now).unwrap() {
        Admission::Run(RunBasis {
            step_claim: Some(e),
            ..
        }) => e,
        other => panic!("not admitted: {other:?}"),
    }
}

fn status(db: &Db, step: &str) -> Option<ClaimStatus> {
    StepClaims::new(db)
        .step("plan:p1", 1, step)
        .unwrap()
        .map(|c| c.status)
}

#[test]
fn only_a_state_changing_call_takes_a_step() {
    let db = Db::open_in_memory().unwrap();
    approved_plan(&db);
    let now = hatch_core::time::now();
    let read = admit(&db, Some(&scope("s1")), ActionClass::ReadPersonal, &now).unwrap();
    assert_eq!(read, Admission::Run(RunBasis::default()));
    let unplanned = admit(&db, None, ActionClass::WriteFile, &now).unwrap();
    assert_eq!(unplanned, Admission::Run(RunBasis::default()));
    take(&db, "s1");
    let again = admit(&db, Some(&scope("s1")), ActionClass::WriteFile, &now).unwrap();
    assert!(matches!(&again, Admission::Held(h) if h.step_id == "s1"));
    let why = refusal(&again, "ledger_record").unwrap().to_string();
    assert!(why.contains("being carried out by chat:s"), "{why}");
}

#[test]
fn a_direct_call_settles_its_step_by_its_effect() {
    let db = Db::open_in_memory().unwrap();
    approved_plan(&db);
    let now = hatch_core::time::now();
    let class = ActionClass::WriteFile;
    let e = take(&db, "s1");
    settle(
        &db,
        &e,
        &DispatchFacts::finished(class, None, "saved", Trust::System),
        &now,
    )
    .unwrap();
    assert_eq!(status(&db, "s1"), Some(ClaimStatus::Done));
    let e = take(&db, "s2");
    let partial = DispatchFacts::failed(
        Some(class),
        Some("partially_applied".into()),
        FailureStage::InRun,
    );
    settle(&db, &e, &partial, &now).unwrap();
    assert_eq!(status(&db, "s2"), Some(ClaimStatus::Unknown));
    let e = take(&db, "s3");
    let declined = DispatchFacts::failed(
        Some(class),
        Some("not_attempted".into()),
        FailureStage::InRun,
    );
    settle(&db, &e, &declined, &now).unwrap();
    assert_eq!(status(&db, "s3"), None);
    let e = take(&db, "s4");
    settle(
        &db,
        &e,
        &DispatchFacts::not_executed(Some(class), Some("denied".into())),
        &now,
    )
    .unwrap();
    assert_eq!(status(&db, "s4"), None);
}

#[test]
fn an_unknown_step_names_what_to_reconcile_it_by() {
    let db = Db::open_in_memory().unwrap();
    approved_plan(&db);
    let now = hatch_core::time::now();
    let e = take(&db, "s1");
    let key = intent_key(&e);
    assert_eq!(execution_of_intent(&key), Some(e.as_str()));
    let unknown = DispatchFacts::failed(
        Some(ActionClass::WriteFile),
        Some("connector".into()),
        FailureStage::InRun,
    );
    settle(&db, &e, &unknown, &now).unwrap();
    let held = StepClaims::new(&db)
        .step("plan:p1", 1, "s1")
        .unwrap()
        .unwrap();
    assert_eq!(settle_subject(&held), e);
    let why = held_state(&held);
    assert!(
        why.contains(&format!("hatch approvals settle {e}")),
        "{why}"
    );
}

#[test]
fn a_call_answered_by_an_earlier_handling_frees_its_step() {
    let db = Db::open_in_memory().unwrap();
    approved_plan(&db);
    let now = hatch_core::time::now();
    let e = take(&db, "s1");
    let handled = DispatchFacts {
        outcome: DispatchOutcome::AlreadyHandled(hatch_policy::ApprovalStatus::Executed),
        approval_id: Some("apr_x".into()),
        ..DispatchFacts::not_executed(Some(ActionClass::WriteFile), None)
    };
    settle(&db, &e, &handled, &now).unwrap();
    assert_eq!(status(&db, "s1"), None);
}
