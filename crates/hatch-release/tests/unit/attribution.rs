use super::*;

fn ev() -> FailureEvidence {
    FailureEvidence::default()
}

#[test]
fn rule_order_covers_each_class() {
    let mut e = ev();
    e.policy_denied = true;
    assert_eq!(classify(&e), (FailureClass::Permission, Stage::Approve));

    let mut e = ev();
    e.approval_involved = true;
    e.failure_kind = Some("needs_human".into());
    assert_eq!(classify(&e), (FailureClass::Permission, Stage::Approve));

    let mut e = ev();
    e.receipt_mismatch = true;
    assert_eq!(classify(&e), (FailureClass::Delivery, Stage::Verify));

    let mut e = ev();
    e.context_lost = true;
    assert_eq!(classify(&e), (FailureClass::Context, Stage::Execute));

    let mut e = ev();
    e.model_error = true;
    assert_eq!(classify(&e), (FailureClass::Model, Stage::Dispatch));

    let mut e = ev();
    e.failure_kind = Some("transient".into());
    assert_eq!(classify(&e), (FailureClass::Runtime, Stage::Execute));

    let mut e = ev();
    e.failure_kind = Some("needs_human".into());
    assert_eq!(classify(&e), (FailureClass::Context, Stage::Execute));

    let mut e = ev();
    e.failure_kind = Some("permanent".into());
    e.tool_fault = true;
    assert_eq!(classify(&e), (FailureClass::Tool, Stage::Execute));

    let mut e = ev();
    e.failure_kind = Some("permanent".into());
    assert_eq!(classify(&e), (FailureClass::Model, Stage::Plan));

    assert_eq!(classify(&ev()), (FailureClass::Runtime, Stage::Execute));
}

#[test]
fn permission_beats_receipt_mismatch() {
    // A denied call that also mismatches is a permission fault:
    // the delivery never legitimately happened.
    let mut e = ev();
    e.policy_denied = true;
    e.receipt_mismatch = true;
    assert_eq!(classify(&e), (FailureClass::Permission, Stage::Approve));
}

#[test]
fn class_and_stage_round_trip() {
    for c in FailureClass::all() {
        assert_eq!(FailureClass::parse(c.as_str()), Some(c));
    }
    for s in [
        Stage::Plan,
        Stage::Dispatch,
        Stage::Execute,
        Stage::Verify,
        Stage::Approve,
        Stage::Deliver,
    ] {
        assert_eq!(Stage::parse(s.as_str()), Some(s));
    }
    assert_eq!(FailureClass::parse("nope"), None);
    assert_eq!(Stage::parse("nope"), None);
}
