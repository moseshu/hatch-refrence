//! T09a at the user's own entry: a plain approval, a dry run, a rejection
//! and the explicit "another one" of a write that may repeat an open one.

#![cfg(test)]

use super::approval_service::{ApprovalService, ServiceOutcome};
use super::approval_service_drill_helpers::*;
use hatch_core::Result;
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_tools::{ActionExecutor, ExecContext, WriteTarget};
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn refusal(outcome: ServiceOutcome) -> String {
    match outcome {
        ServiceOutcome::Refused(why) => why,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn only_an_explicit_choice_repeats_a_write_with_no_known_outcome() {
    let (db, app, _home, now) = setup();
    let q = ApprovalQueue::new(&db);
    let status = |id: &str| q.get(id).unwrap().status;
    let (ran, again) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));

    let open = outside_action(&db, "t09a-1", &now);
    let losing = ApprovalService::with_executor(&app, stub(&ran, loses_the_receipt));
    let lost = losing.approve_and_execute(&open, "", false, &now).unwrap();
    assert!(matches!(lost, ServiceOutcome::Ambiguous(_)), "{lost:?}");

    let service = ApprovalService::with_executor(&app, stub(&again, succeeds));
    let next = outside_action(&db, "t09a-2", &now);
    // Nobody showed the user what it may repeat, so not even the explicit
    // choice counts yet; the refusal shows it.
    refusal(service.approve_independent(&next, "", false, "user", &now).unwrap());
    assert!(q.get(&next).unwrap().reasons.iter().any(|r| r.contains(&open)));

    let why = refusal(service.approve_and_execute(&next, "", false, &now).unwrap());
    assert!(why.contains(&open) && why.contains("--independent"), "{why}");
    refusal(service.approve_independent(&next, "", true, "user", &now).unwrap());
    assert_eq!((again.load(Ordering::SeqCst), status(&next)), (0, ApprovalStatus::Pending));
    assert!(q.shown_risks(&next).unwrap().iter().all(|r| !r.accepted), "a refusal accepts nothing");

    let done = service.approve_independent(&next, "", false, "user", &now).unwrap();
    assert!(matches!(done, ServiceOutcome::Executed(_)), "{done:?}");
    assert_eq!((again.load(Ordering::SeqCst), status(&next)), (1, ApprovalStatus::Executed));
    assert_eq!(status(&open), ApprovalStatus::NeedsReview, "the first one is settled by nobody");

    // The choice was for that one approval.
    let third = outside_action(&db, "t09a-3", &now);
    refusal(service.approve_and_execute(&third, "", false, &now).unwrap());
    refusal(service.approve_and_execute(&third, "", false, &now).unwrap());
    // Rejecting needs no such choice.
    assert_eq!(service.reject(&third, "", &now).unwrap(), Ok(ApprovalStatus::Rejected));

    // Found not to have happened, it holds nothing any more.
    q.reconcile(&open, false, "not on their list", &now).unwrap();
    let fourth = outside_action(&db, "t09a-4", &now);
    let done = service.approve_and_execute(&fourth, "", false, &now).unwrap();
    assert!(matches!(done, ServiceOutcome::Executed(_)), "{done:?}");
    assert_eq!((ran.load(Ordering::SeqCst), again.load(Ordering::SeqCst)), (1, 2));
}

/// Someone else approves while this request is on its way: after it found
/// the approval pending, before it decides. That decision and what it was
/// made on stay, and this one does nothing.
#[test]
fn a_request_overtaken_by_another_decision_changes_nothing() {
    struct Overtaken(Arc<AtomicUsize>);
    impl ActionExecutor for Overtaken {
        fn write_target(&self, _payload: &Value) -> WriteTarget {
            WriteTarget::at(&["elsewhere"], Value::Null)
        }
        fn permitted(&self, _payload: &Value, ctx: &ExecContext) -> Result<()> {
            let q = ApprovalQueue::new(ctx.db);
            if q.get(ctx.approval_id)?.status == ApprovalStatus::Pending {
                q.bind_basis(ctx.approval_id, "as the first one saw it", &ctx.now)?;
                q.decide(ctx.approval_id, true, "the first", &ctx.now)?;
            }
            Ok(())
        }
        fn kind(&self) -> &'static str {
            DRILL_KIND
        }
        fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("done".into())
        }
    }
    for independent in [true, false] {
        let (db, app, _home, now) = setup();
        let q = ApprovalQueue::new(&db);
        let ran = Arc::new(AtomicUsize::new(0));
        let service = ApprovalService::with_executor(&app, Arc::new(Overtaken(ran.clone())));
        let id = outside_action(&db, "t09a-late", &now);
        let late = if independent {
            service.approve_independent(&id, "", false, "user", &now)
        } else {
            service.approve_and_execute(&id, "", false, &now)
        };
        assert!(refusal(late.unwrap()).contains("approved"));
        let a = q.get(&id).unwrap();
        assert_eq!((a.status, a.note.as_str()), (ApprovalStatus::Approved, "the first"));
        assert_eq!(q.basis(&id).unwrap().as_deref(), Some("as the first one saw it"));
        assert!(q.shown_risks(&id).unwrap().is_empty());
        // Carried out later, it is held to what the first one saw.
        let outcome = service.execute_decided(&id, &now).unwrap();
        assert!(!matches!(outcome, ServiceOutcome::Executed(_)), "{outcome:?}");
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }
}
