use super::*;

#[test]
fn an_error_envelope_marks_a_finished_call_failed() {
    let mcp = r#"{"isError":true,"content":[{"type":"text","text":"ledger locked"}]}"#;
    for trust in [Trust::System, Trust::Untrusted] {
        let f = DispatchFacts::finished(ActionClass::WriteFile, None, mcp, trust);
        assert_eq!(f.outcome, DispatchOutcome::Failed, "{trust:?}");
        assert_eq!(f.error_kind.as_deref(), Some(IN_BAND_ERROR));
        assert!(f.ran() && !f.succeeded() && f.may_have_written());
    }
    let own = DispatchFacts::finished(
        ActionClass::WriteFile,
        None,
        r#"{"error":"disk full"}"#,
        Trust::System,
    );
    assert_eq!(own.outcome, DispatchOutcome::Failed);
    let prefixed = DispatchFacts::finished(
        ActionClass::WriteFile,
        None,
        "ERROR: not saved",
        Trust::System,
    );
    assert_eq!(prefixed.outcome, DispatchOutcome::Failed);
}

#[test]
fn words_about_errors_inside_a_result_are_not_a_failure() {
    let page = "Release notes: fixed the bug where the API answered {\"isError\": true} for empty queries.";
    let quoted_mail = "Subject: ERROR budget review\nThe error budget for Q3 is fine.";
    for text in [page, quoted_mail] {
        let f = DispatchFacts::finished(ActionClass::FetchWeb, None, text, Trust::Untrusted);
        assert_eq!(f.outcome, DispatchOutcome::Executed, "{text}");
        assert!(f.succeeded() && !f.may_have_written());
    }
    // Outside text cannot use Hatch's own conventions either: only the
    // protocol envelope counts for untrusted output.
    for text in ["ERROR 404 page not found", r#"{"error":"no such user"}"#] {
        let f = DispatchFacts::finished(ActionClass::FetchWeb, None, text, Trust::Untrusted);
        assert_eq!(f.outcome, DispatchOutcome::Executed, "{text}");
    }
    let ok = DispatchFacts::finished(
        ActionClass::WriteFile,
        None,
        r#"{"error":null,"saved":true}"#,
        Trust::System,
    );
    assert_eq!(ok.outcome, DispatchOutcome::Executed);
}

#[test]
fn only_calls_that_ran_can_have_written() {
    let refused = DispatchFacts::not_executed(Some(ActionClass::WriteFile), Some("denied".into()));
    assert!(!refused.ran() && !refused.may_have_written());
    let found = DispatchFacts::discovered();
    assert_eq!(found.outcome, DispatchOutcome::Discovered);
    assert!(!found.ran() && !found.succeeded() && !found.may_have_written());
    let unknown = DispatchFacts::failed(
        Some(ActionClass::SendMessage),
        Some("unknown_outcome".into()),
        FailureStage::InRun,
    );
    assert_eq!(unknown.outcome, DispatchOutcome::Unknown);
    assert!(unknown.ran() && !unknown.succeeded() && unknown.may_have_written());
    let empty = DispatchFacts::finished(ActionClass::ReadPersonal, None, "  ", Trust::System);
    assert!(empty.succeeded() && empty.empty);
}

#[test]
fn a_failure_is_no_proof_that_nothing_changed() {
    // A batch write that reports an error after its first item landed.
    let partial = r#"{"isError":true,"message":"first item written, second failed"}"#;
    let f = DispatchFacts::finished(ActionClass::WriteFile, None, partial, Trust::Untrusted);
    assert_eq!(f.outcome, DispatchOutcome::Failed);
    assert_eq!(f.effect, EffectStatus::Unknown);
    let write = Some(ActionClass::WriteFile);
    // Inside the tool, no error kind shows nothing changed, refusal kinds
    // included: the error may come after part of the work landed.
    for kind in ["connector", "transient", "io", "unknown_outcome", "error", "invalid", "conflict", "denied", "quota_exceeded"] {
        let f = DispatchFacts::failed(write, Some(kind.into()), FailureStage::InRun);
        assert_eq!(f.effect, EffectStatus::Unknown, "{kind}");
        assert!(f.may_have_written() && f.effect.uncertain(), "{kind}");
    }
    // Only the executor's explicit declaration does.
    let f = DispatchFacts::failed(write, Some("not_attempted".into()), FailureStage::InRun);
    assert_eq!(f.effect, EffectStatus::NoEffect);
    // A declared partial application is neither no effect nor applied.
    let f = DispatchFacts::failed(write, Some("partially_applied".into()), FailureStage::InRun);
    assert_eq!(f.effect, EffectStatus::PartiallyApplied);
    assert!(f.effect.uncertain());
    // Before the tool is entered, a refusal kind shows nothing ran.
    for kind in ["invalid", "conflict", "denied", "not_attempted", "secret_rejected"] {
        let f = DispatchFacts::failed(write, Some(kind.into()), FailureStage::BeforeRun);
        assert_eq!(f.effect, EffectStatus::NoEffect, "{kind}");
    }
    let f = DispatchFacts::failed(write, Some("storage".into()), FailureStage::BeforeRun);
    assert_eq!(f.effect, EffectStatus::Unknown);
    // A read that failed changed nothing, whatever the error.
    let f = DispatchFacts::failed(Some(ActionClass::ReadPersonal), Some("connector".into()), FailureStage::InRun);
    assert_eq!(f.effect, EffectStatus::NoEffect);
    // A write that reported success applied.
    let f = DispatchFacts::finished(ActionClass::WriteFile, None, "saved", Trust::System);
    assert_eq!(f.effect, EffectStatus::Applied);
}

#[test]
fn an_approval_run_is_read_with_the_shared_rule() {
    use hatch_policy::{ActionEffect, ApprovalStatus};
    let class = ActionClass::ThirdPartyCall;
    let f = DispatchFacts::of_approval(class, "apr_1".into(), ActionEffect::Applied, ApprovalStatus::Executed, "ok");
    assert_eq!((f.outcome, f.effect), (DispatchOutcome::Executed, EffectStatus::Applied));
    // An executed approval whose reply was an error is not done.
    let f = DispatchFacts::of_approval(class, "apr_2".into(), ActionEffect::Uncertain, ApprovalStatus::Executed, "partial");
    assert_eq!((f.outcome, f.effect), (DispatchOutcome::Failed, EffectStatus::Unknown));
    let f = DispatchFacts::of_approval(class, "apr_3".into(), ActionEffect::Uncertain, ApprovalStatus::NeedsReview, "");
    assert_eq!(f.outcome, DispatchOutcome::Unknown);
    let f = DispatchFacts::of_approval(class, "apr_4".into(), ActionEffect::NotRun, ApprovalStatus::Invalidated, "");
    assert_eq!((f.outcome, f.effect), (DispatchOutcome::NotExecuted, EffectStatus::NoEffect));
}
