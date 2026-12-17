use super::*;

#[test]
fn contexts_are_stored_once_and_secrets_redacted() {
    let mut d = Diagnostics::default();
    let a = d.context("profile line\napi key sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
    let b = d.context("profile line\napi key sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
    assert_eq!(a, b);
    assert_eq!(d.contexts.len(), 1);
    assert!(!d.contexts[&a].contains("sk-ant-api03-AAAA"), "{}", d.contexts[&a]);

    d.sessions.push(SessionTrace {
        day: "D1".into(),
        session: "s/1".into(),
        turns: vec![TraceTurn { contexts: vec![a.clone()], ..Default::default() }],
    });
    let tmp = tempfile::tempdir().unwrap();
    d.write(tmp.path()).unwrap();
    assert!(tmp.path().join("traces/01-s_1.json").is_file());
    assert!(tmp.path().join(format!("contexts/{a}.txt")).is_file());
}
