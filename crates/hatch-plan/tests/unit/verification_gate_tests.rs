use super::*;
use hatch_tools::verification::Layer;

fn check(verdict: Verdict, layer: Layer, enforced: bool) -> EvidenceCheck {
    EvidenceCheck {
        verdict,
        ..EvidenceCheck::unknown("test", "t")
    }
    .with_layer(layer, enforced)
}

#[test]
fn gate_equals_verdict_when_everything_enforced() {
    let checks = vec![
        check(Verdict::Pass, Layer::L1, true),
        check(Verdict::Fail, Layer::L1, true),
    ];
    assert_eq!(gate_verdict(&checks), verdict(&checks));
    assert_eq!(gate_verdict(&checks), Verdict::Fail);
    assert_eq!(gate_verdict(&[]), Verdict::Ambiguous);
}

#[test]
fn observe_failure_moves_shadow_not_gate() {
    let checks = vec![
        check(Verdict::Pass, Layer::L1, true),
        check(Verdict::Fail, Layer::L2, false),
    ];
    assert_eq!(gate_verdict(&checks), Verdict::Pass);
    assert_eq!(verdict(&checks), Verdict::Fail);
}

#[test]
fn observe_ambiguous_does_not_block_gate() {
    let checks = vec![
        check(Verdict::Pass, Layer::L1, true),
        check(Verdict::Ambiguous, Layer::L2, false),
    ];
    assert_eq!(gate_verdict(&checks), Verdict::Pass);
    assert_eq!(verdict(&checks), Verdict::Ambiguous);
}

#[test]
fn enforced_failure_still_blocks_with_observe_present() {
    let checks = vec![
        check(Verdict::Fail, Layer::L1, true),
        check(Verdict::Pass, Layer::L2, false),
    ];
    assert_eq!(gate_verdict(&checks), Verdict::Fail);
}

#[test]
fn no_enforced_checks_is_not_applicable_not_ambiguous() {
    let checks = vec![check(Verdict::Fail, Layer::L2, false)];
    assert_eq!(gate_verdict(&checks), Verdict::NotApplicable);
}

#[test]
fn old_report_json_without_layer_fields_still_loads() {
    // A report persisted before layers existed: no layer/enforced
    // on checks, no shadow_verdict on the report.
    let old = r#"{"owner":"p","version":1,"step_id":"s1","contract_digest":"c","rules_digest":"r","mode":"enforce","attempt":1,"observed_at":"2026-11-22T00:00:00Z","verdict":"pass","checks":[{"rule":"file-content-v1","verdict":"pass","effect":"confirmed_applied","source":"workspace_read","resource":"a.txt","expected_digest":"e","observed_digest":"o","reason":"ok"}]}"#;
    let report: VerificationReport = serde_json::from_str(old).unwrap();
    assert_eq!(report.checks[0].layer, Layer::L1);
    assert!(report.checks[0].enforced);
    assert_eq!(report.shadow(), Verdict::Pass);
    assert_eq!(report.shadow_reason(), "");
}
