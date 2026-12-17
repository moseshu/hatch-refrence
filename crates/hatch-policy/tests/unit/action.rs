use super::*;

#[test]
fn taxonomy() {
    for c in ActionClass::ALL {
        assert_eq!(ActionClass::parse(c.as_str()).unwrap(), c);
        assert!(c.default_autonomy() <= c.autonomy_ceiling());
    }
    assert_eq!(ActionClass::SendMessage.reversibility(), Reversibility::Irreversible);
    assert_eq!(ActionClass::Payment.autonomy_ceiling(), Autonomy::Suggest);
    assert_eq!(Autonomy::parse("L2").unwrap(), Autonomy::ActNotify);
    assert!(ActionClass::parse("launch_missiles").is_err());
    assert_eq!(ActionClass::ExecCommand.autonomy_ceiling(), Autonomy::Draft);
    assert_eq!(ActionClass::WriteFile.reversibility(), Reversibility::Reversible);
    // Taint rule (Muse-style): only irreversible classes escalate.
    assert!(!ActionClass::FetchWeb.taint_gated() && !ActionClass::FetchWeb.is_external());
    assert!(!ActionClass::WriteFile.taint_gated() && !ActionClass::WriteCalendar.taint_gated());
    assert!(!ActionClass::BrowseLocal.taint_gated() && ActionClass::BrowseLocal.default_autonomy() == Autonomy::Silent);
    assert!(ActionClass::BrowserSubmit.taint_gated() && ActionClass::BrowserSubmit.is_external());
    assert!(ActionClass::SendMessage.taint_gated() && ActionClass::Payment.taint_gated() && ActionClass::DeleteData.taint_gated() && ActionClass::ExecCommand.taint_gated());
    assert_eq!(ActionClass::BrowserSubmit.autonomy_ceiling(), Autonomy::Draft);
    // Third-party tool calls: approval by default, never configurable away.
    assert_eq!(ActionClass::ThirdPartyCall.default_autonomy(), Autonomy::Draft);
    assert_eq!(ActionClass::ThirdPartyCall.autonomy_ceiling(), Autonomy::Draft);
    assert!(ActionClass::ThirdPartyCall.taint_gated());
}
