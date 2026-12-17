use super::*;
use serde_json::json;

#[test]
fn refs_and_tool_lists() {
    assert_eq!(ref_arg(&json!({"ref": 3})).unwrap(), 3);
    assert_eq!(ref_arg(&json!({"ref": "[7]"})).unwrap(), 7);
    assert!(ref_arg(&json!({})).is_err());
    assert!(BROWSER_READ_TOOLS.iter().all(|t| BROWSER_TOOLS.contains(t)));
    assert!(!BROWSER_READ_TOOLS.contains(&"browser_click") && !BROWSER_READ_TOOLS.contains(&"browser_type"));
}
