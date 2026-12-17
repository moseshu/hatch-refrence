use super::*;

#[test]
fn profiles_by_origin() {
    assert_eq!(profile_for_origin("chat:s1"), PROFILE_MAIN);
    assert_eq!(profile_for_origin("subagent:sa_1"), PROFILE_RESEARCH);
    assert_eq!(profile_for_origin("triage:run1"), PROFILE_SCHEDULER);
    assert!(validate_profile("main").is_ok());
    assert!(validate_profile("../etc").is_err());
    assert!(validate_profile("").is_err());
    let c = BrowserConfig::new(Path::new("/tmp/h"));
    assert_eq!(c.profile_dir("main"), Path::new("/tmp/h/browser/profiles/main"));
    assert!(!c.allow_loopback && !c.ignore_cert_errors && c.headless);
}

#[test]
fn explicit_path_must_be_executable() {
    assert!(find_chromium(Some(Path::new("/definitely/not/here"))).is_none());
}
