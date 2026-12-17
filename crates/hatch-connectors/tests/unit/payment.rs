use super::*;

fn req() -> PaymentRequest {
    PaymentRequest {
        amount_minor: "45000".into(),
        currency: "USD".into(),
        payee: "example merchant".into(),
        description: "test charge".into(),
    }
}

#[test]
fn payment_is_only_a_suggestion_never_executed() {
    let err = request_payment(&req()).unwrap_err();
    assert!(err.to_string().contains(DENIAL_REASON), "{err}");
    assert!(err.to_string().contains("only a suggestion"), "{err}");
}

#[test]
fn denial_reason_matches_the_gatekeeper_wording() {
    // The gatekeeper denies ActionClass::Payment with the same
    // "suggest only, the user executes it" rule; the stub must not
    // drift into softer wording.
    assert!(DENIAL_REASON.contains("只能由助手提出建议，必须由你本人执行"));
    assert_eq!(CONNECTOR_NAME, "payment");
}
