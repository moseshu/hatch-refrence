use super::*;
use crate::framework::manifest::OpDef;

fn manifest_with_status() -> ConnectorManifest {
    ConnectorManifest {
        name: "t".into(),
        command: "true".into(),
        ops: vec![OpDef {
            name: "status".into(),
            description: String::new(),
            read_only: true,
            args_schema: Value::Object(Default::default()),
        }],
        ..Default::default()
    }
}

#[test]
fn request_line_rejects_unknown_op() {
    let m = manifest_with_status();
    assert!(request_line(&m, "nope", &Value::Null).is_err());
}

#[test]
fn parse_stdout_ok_and_error() {
    assert_eq!(
        parse_stdout("{\"ok\":true,\"result\":42}\n", "").unwrap(),
        Value::from(42)
    );
    let e = parse_stdout(
        "{\"ok\":false,\"error\":{\"code\":\"not_found\",\"message\":\"gone\"}}\n",
        "",
    )
    .unwrap_err();
    assert!(e.to_string().contains("not_found"));
}

#[test]
fn parse_stdout_empty_reports_stderr_tail() {
    let e = parse_stdout("", "boom: something failed\n").unwrap_err();
    assert!(e.to_string().contains("boom"));
}

#[test]
fn check_env_reports_missing() {
    let mut m = manifest_with_status();
    m.env = vec!["MISSING_VAR".into()];
    let err = check_env(&m, &HashMap::new()).unwrap_err();
    assert!(err.to_string().contains("not_configured"));
}

#[test]
fn status_without_status_op_is_clean_failure() {
    let mut m = manifest_with_status();
    m.ops.clear();
    m.ops.push(OpDef {
        name: "x".into(),
        ..Default::default()
    });
    let s = status(&m, &HashMap::new());
    assert!(!s.ok);
    assert!(s.detail.contains("no `status` op"));
    assert!(!s.guidance.is_empty());
}

#[test]
fn spawn_missing_command_is_clean_error() {
    let m = ConnectorManifest {
        name: "t".into(),
        command: "/nonexistent/definitely-not-a-command".into(),
        ops: vec![OpDef { name: "status".into(), ..Default::default() }],
        ..Default::default()
    };
    assert!(super::call(&m, "status", &Value::Null, &HashMap::new()).is_err());
}
