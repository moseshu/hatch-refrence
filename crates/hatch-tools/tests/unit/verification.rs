use super::*;
use serde_json::json;

#[test]
fn corrects_approval_is_added_and_stripped_only_where_hatch_owns_it() {
    let schema = json!({"type": "object", "properties": {"item": {"type": "string"}}});
    let spec = with_corrects_approval_param(&schema);
    let guidance = spec["properties"][CORRECTS_APPROVAL_ARG]["description"].as_str().unwrap();
    assert!(guidance.contains("changed inputs") && guidance.contains("cannot authorize a retry"));
    assert_eq!(spec["properties"]["item"], schema["properties"]["item"]);
    let (args, link) =
        extract_corrects_approval(&schema, &json!({"item": "A", "corrects_approval": " apr_1 "}));
    assert_eq!(args, json!({"item": "A"}));
    assert_eq!(link.as_deref(), Some("apr_1"));
    let (args, link) =
        extract_corrects_approval(&schema, &json!({"item": "A", "corrects_approval": 7}));
    assert_eq!(args, json!({"item": "A"}));
    assert_eq!(link, None);

    // An object schema without properties gets them.
    let bare = json!({"type": "object"});
    assert!(with_corrects_approval_param(&bare)["properties"][CORRECTS_APPROVAL_ARG].is_object());

    // Not an object schema: unchanged, arguments untouched.
    for schema in [json!({}), json!({"type": "string"}), json!(true)] {
        assert_eq!(with_corrects_approval_param(&schema), schema);
        let args = json!({"corrects_approval": "apr_1"});
        assert_eq!(extract_corrects_approval(&schema, &args), (args.clone(), None));
    }

    // The tool's own property of the same name belongs to the tool.
    let native = json!({
        "type": "object",
        "properties": {"corrects_approval": {"type": "integer"}}
    });
    assert_eq!(with_corrects_approval_param(&native), native);
    let args = json!({"corrects_approval": "apr_1"});
    assert_eq!(extract_corrects_approval(&native, &args), (args.clone(), None));
}

#[test]
fn result_reports_error_covers_envelopes_and_prefixes() {
    assert!(result_reports_error("ERROR: boom"));
    assert!(result_reports_error(r#"{"content":[],"isError":true}"#));
    assert!(result_reports_error(r#"已执行（apr_x）：{"content":[{"text":"Error: nope","type":"text"}],"isError":true}"#));
    assert!(result_reports_error(r#"{"error":"bad"}"#));
    assert!(!result_reports_error(r#"{"content":[],"isError":false}"#));
    assert!(!result_reports_error(r#"已执行（apr_x）：{"path":"/tmp/a.png"}"#));
    assert!(!result_reports_error("plain success text"));
    assert!(!result_reports_error(""));
}

#[test]
fn receipt_tiers() {
    assert_eq!(receipt_check("mcp_call", "").verdict, Verdict::Ambiguous);
    assert_eq!(receipt_check("mcp_call", "ERROR: boom").verdict, Verdict::Fail);
    assert_eq!(
        receipt_check("mcp_call", r#"{"isError":true,"content":[]}"#).verdict,
        Verdict::Fail
    );
    assert_eq!(
        receipt_check("mcp_call", r#"{"error":"nope"}"#).verdict,
        Verdict::Fail
    );
    assert_eq!(
        receipt_check("mcp_call", r#"{"isError":false,"content":[{"type":"text","text":"ok"}]}"#).verdict,
        Verdict::Pass
    );
    assert_eq!(receipt_check("connector_call", "done").verdict, Verdict::Pass);
}

#[test]
fn receipt_declared_paths_must_exist() {
    let dir = std::env::temp_dir().join(format!("hatch-verify-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("out.bin");
    std::fs::write(&file, b"x").unwrap();
    let ok = json!({"content":[{"type":"text","text": json!({"path": file.to_str().unwrap(), "bytes": 1}).to_string()}],"isError":false});
    assert_eq!(receipt_check("mcp_call", &ok.to_string()).verdict, Verdict::Pass);
    let missing = json!({"content":[{"type":"text","text": json!({"path": dir.join("nope.bin").to_str().unwrap()}).to_string()}],"isError":false});
    assert_eq!(receipt_check("mcp_call", &missing.to_string()).verdict, Verdict::Fail);
    let empty = dir.join("empty.bin");
    std::fs::write(&empty, b"").unwrap();
    let empty_json = json!({"path": empty.to_str().unwrap()});
    assert_eq!(receipt_check("mcp_call", &empty_json.to_string()).verdict, Verdict::Fail);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn artifact_contract_checks_declared_files() {
    let dir = std::env::temp_dir().join(format!("hatch-artifact-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), b"hi").unwrap();
    let payload = json!({"root": dir.to_str().unwrap(), "artifacts": ["a.txt"]});
    assert_eq!(
        verify_by_contract(EffectContract::LocalArtifact, "gen", &payload, "").verdict,
        Verdict::Pass
    );
    let payload = json!({"root": dir.to_str().unwrap(), "artifacts": ["missing.txt"]});
    assert_eq!(
        verify_by_contract(EffectContract::LocalArtifact, "gen", &payload, "").verdict,
        Verdict::Fail
    );
    // No declared artifacts: degrades to the receipt check.
    let payload = json!({});
    assert_eq!(
        verify_by_contract(EffectContract::LocalArtifact, "gen", &payload, "ok").verdict,
        Verdict::Pass
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn readonly_contract_needs_no_evidence() {
    let c = verify_by_contract(EffectContract::ReadOnly, "fetch_url", &json!({}), "");
    assert_eq!(c.verdict, Verdict::NotApplicable);
}
