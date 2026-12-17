use super::*;
use serde_json::json;

fn metadata() -> Metadata {
    serde_json::from_value(json!({
        "world":"fixture", "domain":"test", "difficulty":["simple"],
        "inputs":["text"], "artifacts":["text"],
        "tasks": {
            "one": [{"check":"check", "abilities":[6]}],
            "two": [{"check":"expected", "abilities":[9]}]
        }
    }))
    .unwrap()
}

#[test]
fn repeat_distinguishes_failures_missing_and_insufficient() {
    let mut missing_evidence = Round::default();
    missing_evidence.checks.insert("check".into(), false);
    missing_evidence
        .insufficient_evidence
        .insert("check".into());
    let rounds = [
        Some(Round {
            checks: BTreeMap::from([("check".into(), true)]),
            ..Round::default()
        }),
        Some(Round {
            checks: BTreeMap::from([("check".into(), false)]),
            ..Round::default()
        }),
        Some(missing_evidence),
        None,
    ];
    let checks = repeat_checks(&rounds, Some(&metadata()), "pipeline");
    let check = &checks["check"];
    assert_eq!(
        (
            check.passed,
            check.failed,
            check.insufficient,
            check.missing
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(check.pass_rate, Some(0.5));
    assert_eq!(check.pass_range, Some([0.0, 1.0]));
    assert_eq!(checks["expected"].missing, 4);
}

#[test]
fn classifier_uses_only_terminal_evidence_for_the_related_task() {
    let mut round = Round {
        checks: BTreeMap::from([("check".into(), false), ("expected".into(), false)]),
        ..Round::default()
    };
    let report = json!({"tasks": [
        {"id":"one", "turns":[{"stop":"ModelError(\"transient\")"},{"stop":"Answered"}]},
        {"id":"two", "stop":"StepLimit"}
    ]});
    classify(&mut round, &report, Some(&metadata()), "pipeline");
    assert_eq!(round.failures["check"].kind, FailureKind::Quality);
    assert_eq!(round.failures["expected"].kind, FailureKind::Process);
    assert_eq!(round.failures["expected"].reason, "step_limit");
}

#[test]
fn pairing_preserves_void_and_missing_and_scores_each_ability() {
    let meta = metadata();
    let before = Round {
        checks: BTreeMap::from([("check".into(), false)]),
        ..Round::default()
    };
    let after = Round {
        checks: BTreeMap::from([("check".into(), true)]),
        ..Round::default()
    };
    let pairs = pair_round(&meta, "pipeline", Some(&before), Some(&after));
    assert_eq!(pairs[0].outcome, PairOutcome::FailToPass);
    assert_eq!(pairs[1].ability, Some(6));
    assert_eq!(pairs[1].outcome, PairOutcome::FailToPass);
    assert_eq!(pairs[2].outcome, PairOutcome::Insufficient);
    assert!(pair_round(&meta, "pipeline", None, Some(&after))
        .iter()
        .all(|pair| pair.outcome == PairOutcome::Voided));
}
