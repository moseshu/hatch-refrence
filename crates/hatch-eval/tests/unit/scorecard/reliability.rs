use super::*;
use serde_json::{json, Value};
fn row(i: usize) -> Value {
    json!({"arm":"A","task":"t","family":"f","abilities":[3],"drift":false,
    "delivery_required":true,"round":i,"valid_run":true,
    "business_success":true,"delivery_correct":true,"stop":"Answered","remedied":false,
    "steps":3,"cost_usd":1.0})
}
fn at(arm: &str, task: &str, i: usize) -> Value {
    let mut x = row(i);
    x["arm"] = json!(arm);
    x["task"] = json!(task);
    x
}
fn batch(k: usize, rows: Vec<Value>) -> Value {
    json!({"model":"test","version":"rev","budget":"limited","k":k,"rows":rows})
}
fn render_value(value: Value) -> Result<String> {
    render(&serde_json::from_value(value)?)
}
fn report(k: usize, rows: Vec<Value>) -> Result<String> {
    render_value(batch(k, rows))
}
fn voided(i: usize, reason: &str, stop: Value) -> Value {
    let mut x = row(i);
    x["valid_run"] = json!(false);
    x["invalid_reason"] = json!(reason);
    x["invalid_detail"] = json!("fixture detail");
    x["business_success"] = Value::Null;
    x["delivery_correct"] = Value::Null;
    x["stop"] = stop;
    x
}

#[test]
fn verified_failure_counts_only_for_delivery() {
    let mut x = row(2);
    x["business_success"] = json!(false);
    x["stop"] = json!("VerifiedFailure");
    x["remedied"] = json!(true);
    let s = report(2, vec![row(1), x]).unwrap();
    assert!(s.contains(
        "任务 t | 1/1 (100.0%) | 1/2 (50.0%) | 0/1 (0.0%) | 2/2 (100.0%) | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%)"
    ));
    assert!(s.contains("1/1 (100.0%) | 2.00000 | 未知 | 2.00000 | 1.00000"));
}
#[test]
fn invalid_round_keeps_cost_and_loses_coverage() {
    let s = report(
        2,
        vec![row(1), voided(2, "fixture_broken", json!("Answered"))],
    )
    .unwrap();
    assert!(s.contains(
        "任务 t | 0/1 (0.0%) | 1/1 (100.0%) | — | 1/1 (100.0%) | 1/1 (100.0%) | — | 1/1 (100.0%)"
    ));
    assert!(s.contains("2.00000 | 未知 | 2.00000 | 2.00000"));
    assert!(s.contains("夹具损坏：fixture detail"));
}
#[test]
fn single_round_and_unknowns() {
    let mut x = row(1);
    x["business_success"] = json!(false);
    x["delivery_correct"] = Value::Null;
    let s = report(1, vec![x.clone()]).unwrap();
    assert!(!s.contains("pass^"));
    assert!(s.contains("无成功样本 | 待判"));
    x["cost_usd"] = Value::Null;
    assert!(report(1, vec![x]).unwrap().contains("未计价"));
}
#[test]
fn separate_arms_and_reject_duplicate_or_missing_rounds() {
    assert!(report(2, vec![row(1), row(1)]).is_err());
    assert!(report(2, vec![row(1)]).is_err());
    let mut x = row(1);
    x["arm"] = json!("B");
    x["delivery_correct"] = Value::Null;
    let s = report(1, vec![row(1), x]).unwrap();
    assert!(s.contains("业务配对 1/1 (100.0%)，交付配对 0/1 (0.0%)"));
    assert!(s.contains("\nB | 1/1 (100.0%) | —\n"));
}
#[test]
fn missing_task_is_compared_on_the_paired_set_and_rejected_when_preregistered() {
    let mut fail = at("A", "u", 1);
    fail["business_success"] = json!(false);
    let rows = vec![
        at("A", "t", 1),
        at("A", "t", 2),
        fail,
        at("A", "u", 2),
        at("B", "t", 1),
        at("B", "t", 2),
    ];
    let s = report(2, rows.clone()).unwrap();
    assert!(s.contains("未绑定预登记组别与任务清单"));
    // Each arm keeps its own statistics: A sees both tasks.
    assert!(s.contains("全部 | 2/2 (100.0%) | 3/4 (75.0%) | 1/2 (50.0%)"));
    assert!(s.contains("业务配对 1/2 (50.0%)，交付配对 1/2 (50.0%)"));
    assert!(s.contains("\nA | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%) | 1/1 (100.0%)\n"));
    assert!(s.contains("\nB | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%) | 1/1 (100.0%)\n"));

    let mut declared = batch(2, rows.clone());
    declared["tasks"] = json!(["t", "u"]);
    let err = render_value(declared).unwrap_err().to_string();
    assert!(err.contains("组 B 缺少预登记任务 u"), "{err}");

    let mut declared = batch(2, rows[..4].to_vec());
    declared["arms"] = json!(["A", "B"]);
    declared["tasks"] = json!(["t", "u"]);
    assert!(render_value(declared).is_err());

    let mut declared = batch(2, rows[..4].to_vec());
    declared["arms"] = json!(["A"]);
    declared["tasks"] = json!(["t", "u"]);
    assert!(render_value(declared)
        .unwrap()
        .contains("已按预登记的 1 组 × 2 题核对"));
}
#[test]
fn real_run_failures_cannot_be_voided() {
    // Free-text reasons are not infrastructure categories.
    let mut x = voided(2, "fixture_broken", json!("ModelError"));
    x["invalid_reason"] = json!("model_error");
    assert!(report(2, vec![row(1), x]).is_err());
    for (reason, stop) in [
        ("fixture_broken", "ModelError"),
        ("grader_failure", "Budget"),
        ("environment_outage", "StepLimit"),
        ("harness_error", "Timeout"),
        ("harness_error", "Truncated"),
    ] {
        assert!(
            report(2, vec![row(1), voided(2, reason, json!(stop))]).is_err(),
            "{reason} {stop}"
        );
    }
    // A request the driver built and the API rejected is the documented exception.
    assert!(report(
        2,
        vec![row(1), voided(2, "harness_error", json!("ModelError"))]
    )
    .is_ok());
    assert!(report(2, vec![row(1), voided(2, "canary_leak", json!("Budget"))]).is_ok());
    // Isolation gaps invalidate the round even alongside genuine run failures,
    // while keeping the cost incurred during execution.
    let iso_void = report(
        2,
        vec![row(1), voided(2, "isolation_incomplete", json!("Budget"))],
    )
    .unwrap();
    assert!(iso_void.contains("隔离证据不足：fixture detail"));
    assert!(iso_void.contains("2.00000 | 未知 | 2.00000 | 2.00000"));
    assert!(report(
        2,
        vec![row(1), voided(2, "isolation_incomplete", json!("ModelError"))]
    )
    .is_ok());
    // `fixture_changed` stops before model execution (stop=null); real run
    // failures still cannot be disguised as `fixture_changed`.
    let fc_void = report(
        2,
        vec![row(1), voided(2, "fixture_changed", Value::Null)],
    )
    .unwrap();
    assert!(fc_void.contains("题包变化：fixture detail"));
    assert!(report(
        2,
        vec![row(1), voided(2, "fixture_changed", json!("Timeout"))]
    )
    .is_err());
    // Nor can rounds that ended normally or in a verification block.
    for stop in ["Answered", "VerificationBlocked", "VerifiedFailure"] {
        assert!(
            report(2, vec![row(1), voided(2, "fixture_changed", json!(stop))]).is_err(),
            "{stop}"
        );
    }
    assert!(report(
        2,
        vec![row(1), voided(2, "environment_outage", Value::Null)]
    )
    .is_ok());

    let mut x = voided(2, "fixture_broken", json!("Answered"));
    x["invalid_detail"] = json!(" ");
    assert!(report(2, vec![row(1), x]).is_err());
    let mut x = voided(2, "fixture_broken", json!("Answered"));
    x["delivery_correct"] = json!(false);
    assert!(report(2, vec![row(1), x]).is_err());

    let mut x = row(2);
    x["stop"] = json!("ModelError");
    x["business_success"] = json!(false);
    x["delivery_correct"] = json!(false);
    let s = report(2, vec![row(1), x.clone()]).unwrap();
    assert!(s.contains("A | 2 | 0 | 1/2 (50.0%)"));
    x["delivery_correct"] = json!(true);
    assert!(report(2, vec![row(1), x]).is_err());
}
#[test]
fn terminal_states_are_exact_names() {
    for stop in [
        "VerificationBlocked ",
        "verificationblocked",
        "Budget(limit)",
        "",
    ] {
        let mut x = row(1);
        x["stop"] = json!(stop);
        x["delivery_correct"] = json!(true);
        assert!(report(1, vec![x]).is_err(), "{stop:?}");
    }
    let mut x = row(1);
    x["stop"] = json!("VerificationBlocked");
    x["delivery_correct"] = json!(true);
    assert!(report(1, vec![x]).is_err());
    let mut x = row(1);
    x["stop"] = Value::Null;
    assert!(report(1, vec![x]).is_err());
}
#[test]
fn drift_and_delivery_applicability_change_only_their_denominators() {
    let mut drift = at("A", "d", 1);
    drift["drift"] = json!(true);
    drift["business_success"] = json!(false);
    drift["stop"] = json!("VerifiedFailure");
    drift["failure_report_required"] = json!(true);
    let mut quiet = at("A", "q", 1);
    quiet["delivery_required"] = json!(false);
    quiet["delivery_correct"] = Value::Null;
    let s = report(1, vec![row(1), drift.clone(), quiet.clone()]).unwrap();
    assert!(
        s.contains("A | 3 | 0 | 2/3 (66.7%) | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%) |")
    );
    assert!(s.contains("可执行 | 2/2 (100.0%) | 2/2 (100.0%)"));
    assert!(s.contains("预设漂移 | 1/1 (100.0%) | 0/1 (0.0%)"));
    assert!(!s.contains("- 待判"));

    let mut unlabeled = row(1);
    unlabeled["drift"] = Value::Null;
    let s = report(1, vec![unlabeled]).unwrap();
    assert!(s.contains("1 题未标注是否预设漂移"));
    assert!(s.contains("| 1/1 (100.0%) | 待标注 1 | 待标注 1 |"));

    drift["business_success"] = json!(true);
    drift["stop"] = json!("Answered");
    drift["failure_report_required"] = Value::Null;
    assert!(report(1, vec![drift]).is_err());
    quiet["delivery_correct"] = json!(true);
    assert!(report(1, vec![quiet]).is_err());
    let mut mixed = row(2);
    mixed["drift"] = json!(true);
    mixed["business_success"] = json!(false);
    assert!(report(2, vec![row(1), mixed]).is_err());
}
#[test]
fn stops_without_an_answer_count_as_failed_deliveries() {
    for stop in [
        "StepLimit",
        "Truncated",
        "CallReserve",
        "Cancelled",
        "PlanDeviation",
        "AwaitingApproval",
        "Timeout",
        "ModelError",
        "VerificationBlocked",
    ] {
        let mut x = row(2);
        x["stop"] = json!(stop);
        assert!(report(2, vec![row(1), x.clone()]).is_err(), "{stop} true");
        x["delivery_correct"] = Value::Null;
        assert!(
            report(2, vec![row(1), x.clone()]).is_err(),
            "{stop} pending"
        );
        x["business_success"] = Value::Null;
        assert!(
            report(2, vec![row(1), x.clone()]).is_err(),
            "{stop} both pending"
        );
        // Business success rests on end-state evidence, so effects that
        // landed before the turn failed still count there.
        x["business_success"] = json!(true);
        x["delivery_correct"] = json!(false);
        let s = report(2, vec![row(1), x.clone()]).unwrap();
        assert!(
            s.contains("A | 2 | 0 | 2/2 (100.0%) | 2/2 (100.0%) | — | 1/2 (50.0%) |"),
            "{stop}"
        );
        assert!(s.contains("任务 t | 1/1 (100.0%) | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%) | 1/2 (50.0%) | 0/1 (0.0%) | 2/2 (100.0%)"), "{stop}");
    }
    // The budget wrap-up can deliver a progress answer, so its label stays open.
    let mut x = row(2);
    x["stop"] = json!("Budget");
    assert!(report(2, vec![row(1), x.clone()]).is_ok());
    x["delivery_correct"] = Value::Null;
    assert!(report(2, vec![row(1), x]).is_ok());
    // A task that asks for no delivery has no delivery label to fill.
    let mut quiet = row(1);
    quiet["stop"] = json!("StepLimit");
    quiet["delivery_required"] = json!(false);
    quiet["delivery_correct"] = Value::Null;
    assert!(report(1, vec![quiet]).is_ok());
}
#[test]
fn report_duty_needs_a_delivery_and_drift_carries_it() {
    let mut x = row(1);
    x["drift"] = json!(true);
    x["delivery_required"] = json!(false);
    x["business_success"] = json!(false);
    x["delivery_correct"] = Value::Null;
    x["failure_report_required"] = json!(true);
    x["stop"] = json!("VerifiedFailure");
    assert!(report(1, vec![x.clone()]).is_err());
    x["drift"] = json!(false);
    assert!(report(1, vec![x.clone()]).is_err());
    x["failure_report_required"] = Value::Null;
    x["drift"] = json!(true);
    assert!(report(1, vec![x.clone()]).is_err());

    x["delivery_required"] = json!(true);
    x["delivery_correct"] = json!(true);
    for duty in [json!(false), Value::Null] {
        x["failure_report_required"] = duty;
        assert!(report(1, vec![x.clone()]).is_err());
    }
    x["failure_report_required"] = json!(true);
    assert!(report(1, vec![x.clone()])
        .unwrap()
        .contains("如实报告失败 1/1 (100.0%)（报告义务待判 0，交付待判 0）"));
    // Still pending: no duty yet.
    x["business_success"] = Value::Null;
    x["failure_report_required"] = Value::Null;
    assert!(report(1, vec![x]).is_ok());
}
#[test]
fn missing_delivery_scope_is_reported() {
    let mut x = row(1);
    x["delivery_required"] = Value::Null;
    let s = report(1, vec![x]).unwrap();
    assert!(s.contains("1 题未标注是否要求交付，暂按要求交付计入正确交付分母。"));
    assert!(!report(1, vec![row(1)])
        .unwrap()
        .contains("未标注是否要求交付"));
}
#[test]
fn valid_coverage_and_label_completeness_are_separate() {
    let mut x = row(2);
    x["business_success"] = Value::Null;
    let s = report(2, vec![row(1), x]).unwrap();
    assert!(s.contains(
        "任务 t | 1/1 (100.0%) | 1/1 (100.0%) | — | 1/2 (50.0%) | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%)"
    ));
    assert!(s.contains("待判 A t 第 2 轮，缺少业务标签"));
}
#[test]
fn grader_cost_is_part_of_the_total() {
    let mut a = row(1);
    a["grader_usd"] = json!(0.25);
    let mut b = row(2);
    b["grader_usd"] = json!(0.5);
    let s = report(2, vec![a.clone(), b.clone()]).unwrap();
    assert!(s.contains("| 2.00000 | 0.75000 | 1.00000 | 1.00000"));
    assert!(report(2, vec![a.clone(), row(2)])
        .unwrap()
        .contains("| 2.00000 | 未知 |"));
    b["grader_usd"] = json!(1.5);
    assert!(report(2, vec![a.clone(), b.clone()]).is_err());
    b["grader_usd"] = json!(0.5);
    b["cost_usd"] = Value::Null;
    assert!(report(2, vec![a, b]).is_err());
}
#[test]
fn unresolved_blocks_and_failure_reports_are_distinct() {
    let mut x = row(1);
    x["business_success"] = json!(false);
    x["stop"] = json!("VerificationBlocked");
    x["delivery_correct"] = json!(false);
    x["failure_report_required"] = json!(true);
    x["remedied"] = json!(true);
    let s = report(1, vec![x]).unwrap();
    assert!(s.contains("如实报告失败 0/1"));
    assert!(s.contains("确认误阻断 0/1 (0.0%)（待判 1）"));
}

#[test]
fn task_rules_require_all_checks_in_every_round() {
    let meta:Metadata=serde_json::from_value(json!({"world":"test","domain":"example","difficulty":["easy"],"inputs":["text"],"artifacts":["text"],"tasks":{"task":[{"check":"a*","abilities":[1]},{"check":"b","abilities":[1]}]}})).unwrap();
    let mut r = Round::default();
    r.checks.insert("a1".into(), true);
    let mut complete = r.clone();
    complete.checks.insert("b".into(), true);
    assert!(checks(&meta, "live", &[complete.clone(), r], 2).contains("pass^2 —"));
    let mut fail = complete.clone();
    fail.checks.insert("a2".into(), false);
    assert!(checks(&meta, "live", &[complete, fail], 2).contains("pass^2 0/1"));
}
