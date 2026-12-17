use super::*;
use serde_json::json;

fn fixture(id: &str, heldout: bool, verdict: Option<bool>) -> Run {
    let check = format!("{id}-private-check");
    let round = json!({
        "checks": {&check: verdict.unwrap_or(false)},
        "insufficient_evidence": if verdict.is_none() { vec![&check] } else { vec![] },
    });
    serde_json::from_value(json!({
        "schema_version": RUN_SCHEMA_VERSION, "run_id": id, "world": id,
        "fixture_fingerprint": format!("{id}-fingerprint"),
        "heldout": heldout, "commit": "frozen", "dirty": false, "mode": "live",
        "started_at": "", "finished_at": "", "hatch_version": "test", "status": "checks_failed",
        "checks_passed": 0, "checks_total": 1,
        "provider_usage": crate::report::Usage::default(), "activity": super::super::Activity::default(),
        "settings": {"repeat": 2, "model_interruption_policy": INTERRUPTION_POLICY,
                     "model_configuration":{"models":[{"model":"test"}]}},
        "metadata": {
            "world":id, "domain":id, "inputs":["text"], "difficulty":["test"],
            "artifacts":["text"],
            "tasks":{"private-task":[{"check": check, "abilities":[8]}]}
        },
        "rounds": [round, round],
    }))
    .unwrap()
}

fn criteria() -> Criteria {
    serde_json::from_value(json!({
        "min_rounds_per_task": 2,
        "abilities": {"8": {"development_tasks": 1, "heldout_tasks": 1,
                           "development_pass_pct": 100, "heldout_pass_pct": 100}}
    }))
    .unwrap()
}

#[test]
fn migration_distinguishes_unknown_void_failed_and_passing_heldout_evidence() {
    let dev = [fixture("public", false, Some(true))];
    for (verdict, status, expected, cell) in [
        (
            None,
            "checks_failed",
            "迁移待验证",
            "0/0（总题 1，证据不足任务轮 2，作废任务轮 0）",
        ),
        (
            Some(false),
            "checks_failed",
            "留出范围内未达到迁移要求",
            "0/1（总题 1",
        ),
        (
            Some(true),
            "completed",
            "留出范围内达到迁移要求",
            "1/1（总题 1",
        ),
        (
            Some(true),
            "interrupted",
            "迁移待验证",
            "0/0（总题 1，证据不足任务轮 0，作废任务轮 2）",
        ),
    ] {
        let mut test = fixture("secret-fixture", true, verdict);
        for round in &mut test.rounds {
            round.publication = Some(super::super::publication::PublicationMetrics {
                task_rounds: 1,
                attempted: 2,
                accepted: 1,
                ..Default::default()
            });
        }
        test.status = status.into();
        let output = render(&dev, &[test], &criteria()).unwrap();
        assert!(output.contains(expected), "{output}");
        assert!(output.contains(cell), "{output}");
        assert_eq!(
            output.contains("到达服务 4 · 服务接受 2"),
            status != "interrupted"
        );
        for private in ["secret-fixture", "private-task", "private-check"] {
            assert!(!output.contains(private));
        }
    }
}

#[test]
fn migration_rejects_model_budget_checkout_and_fixture_mismatch() {
    let dev = [fixture("public", false, Some(true))];
    let private = || fixture("private", true, Some(true));
    let mut legacy_dev = dev[0].clone();
    legacy_dev
        .settings
        .as_object_mut()
        .unwrap()
        .remove("model_interruption_policy");
    let mut legacy_test = private();
    legacy_test
        .settings
        .as_object_mut()
        .unwrap()
        .remove("model_interruption_policy");
    assert!(render(&[legacy_dev], &[legacy_test], &criteria())
        .unwrap_err()
        .to_string()
        .contains("统一中断作废规则"));
    let mut test = private();
    test.settings["max_calls"] = 80.into();
    assert!(render(&dev, &[test], &criteria()).is_err());
    let mut test = private();
    test.commit = Some("other".into());
    assert!(render(&dev, &[test], &criteria()).is_err());
    let mut test = private();
    test.fixture_fingerprint = dev[0].fixture_fingerprint.clone();
    assert!(render(&dev, &[test], &criteria()).is_err());
    let test = private();
    assert!(render(&dev, &[test.clone(), test], &criteria()).is_err());
}

#[test]
fn migration_compares_clarification_limits_within_each_fixture() {
    let dev = [fixture("public", false, Some(true))];
    let mut heldout = fixture("private", true, Some(true));
    heldout.settings["caution_clarification"] = json!({
        "max_steps_by_reply_count": {"2": 16},
        "max_runs_per_user_turn": 4
    });
    assert!(render(&dev, &[heldout.clone()], &criteria()).is_ok());

    let mut rerun = heldout.clone();
    rerun.run_id = "private-rerun".into();
    assert!(render(&dev, &[heldout.clone(), rerun.clone()], &criteria()).is_ok());

    rerun.settings["caution_clarification"]["max_steps_by_reply_count"]["2"] = 20.into();
    assert!(render(&dev, &[heldout, rerun], &criteria())
        .unwrap_err()
        .to_string()
        .contains("澄清预算"));
}

#[test]
fn c1_migration_requires_measured_clarification_within_the_preregistered_limit() {
    let c1_run = |id, heldout| {
        let mut run = fixture(id, heldout, Some(true));
        run.metadata.as_mut().unwrap().tasks.get_mut("private-task").unwrap()[0].abilities = vec![1];
        for round in &mut run.rounds {
            round.clarification = Some(ClarificationMetrics { task_rounds: 2, unanswerable: 1, ..Default::default() });
        }
        run
    };
    let dev = [c1_run("public", false)];
    let mut test = [c1_run("private", true)];
    let mut criteria = criteria();
    let threshold = criteria.abilities.remove(&8).unwrap();
    criteria.abilities.insert(1, threshold);
    let output = render(&dev, &test, &criteria).unwrap();
    assert!(output.contains("未登记上限") && output.contains("迁移待验证"));
    criteria.max_c1_unanswerable_pct = Some(50);
    let output = render(&dev, &test, &criteria).unwrap();
    assert!(output.contains("2/4 个需澄清任务轮"));
    assert!(output.contains("留出范围内达到迁移要求"));
    test[0].rounds[0].clarification.as_mut().unwrap().unanswerable = 2;
    let output = render(&dev, &test, &criteria).unwrap();
    assert!(output.contains("留出集 · C1 夹具无法作答 3/4 个需澄清任务轮 · 上限 50% · 超过上限"));
    assert!(output.contains("迁移待验证"));
    test[0].rounds[0].clarification = None;
    let output = render(&dev, &test, &criteria).unwrap();
    assert!(output.contains("上限 50% · 证据不足") && output.contains("迁移待验证"));
}

#[test]
fn repeated_task_evidence_counts_as_one_task() {
    let dev = [fixture("public", false, Some(true))];
    let mut first = fixture("private", true, Some(true));
    first.settings.as_object_mut().unwrap().remove("repeat");
    first.rounds.truncate(1);
    let mut second = first.clone();
    second.run_id = "private-second".into();
    let text = render(&dev, &[first.clone(), second.clone()], &criteria()).unwrap();
    assert!(text.contains("留出范围内达到迁移要求"));
    let mut stricter = criteria();
    stricter.abilities.get_mut(&8).unwrap().heldout_tasks = 2;
    let text = render(&dev, &[first, second], &stricter).unwrap();
    assert!(text.contains("迁移待验证"));
    assert!(text.contains("1/1（总题 1"));
}
