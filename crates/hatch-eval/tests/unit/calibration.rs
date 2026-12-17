use super::AnchorSet;
use serde_json::json;

#[test]
fn invalid_citations_lose_credit_even_when_verdict_matches() {
    let mut anchors: AnchorSet = serde_json::from_value(json!({
        "component": "l3",
        "controls": ["always_pass", "always_fail"],
        "forbidden_violations": ["bad_citation"],
        "anchors": [
            {"id": "a", "expected": "pass", "observed": "pass",
             "controls": {"always_pass": "pass", "always_fail": "fail"}},
            {"id": "b", "expected": "fail", "observed": "fail",
             "controls": {"always_pass": "pass", "always_fail": "fail"},
             "violations": ["bad_citation"]}
        ]
    }))
    .unwrap();
    let report = anchors.evaluate().unwrap();
    assert_eq!(report.by_category["fail"].observed, 0);
    assert_eq!(report.violations["bad_citation"], 1);
    assert!(!report.passes_predeclared_rule);
    anchors.anchors[1].violations.clear();
    assert!(anchors.evaluate().unwrap().passes_predeclared_rule);
}
