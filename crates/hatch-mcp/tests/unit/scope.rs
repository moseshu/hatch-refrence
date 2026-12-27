use super::*;

#[test]
fn scope_parse_and_read_classes() {
    use hatch_policy::ActionClass::*;
    assert_eq!(Scope::parse("read"), Ok(Scope::Read));
    assert_eq!(Scope::parse("WRITE"), Ok(Scope::Write));
    assert!(Scope::parse("admin").is_err());
    // Read classes: own data, remote reads, local browsing.
    for c in [ReadPersonal, FetchWeb, BrowseLocal] {
        assert!(is_read_class(c), "{c:?}");
    }
    // Everything else mutates state or sends something out.
    for c in [
        WriteMemory,
        DraftMessage,
        SendMessage,
        WriteCalendar,
        DeleteData,
        Payment,
        WriteFile,
        ExecCommand,
        BrowserSubmit,
    ] {
        assert!(!is_read_class(c), "{c:?}");
    }
}
