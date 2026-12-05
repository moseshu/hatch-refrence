//! Compares independent task sets with one frozen evaluation configuration.

use super::{applies, require_top_level, ClarificationMetrics, Metadata, Run, RUN_SCHEMA_VERSION};
use crate::evaluation::{pair_round, PairCounts, PairOutcome};
use hatch_core::{ids, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

pub const INTERRUPTION_POLICY: &str = "void-model-interrupted-round";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Criteria {
    min_rounds_per_task: usize,
    abilities: BTreeMap<u8, Threshold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_c1_unanswerable_pct: Option<u8>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Threshold {
    development_tasks: usize,
    heldout_tasks: usize,
    development_pass_pct: u8,
    heldout_pass_pct: u8,
}

impl Criteria {
    fn validate(&self) -> Result<()> {
        if self.min_rounds_per_task == 0
            || self.abilities.is_empty()
            || self.max_c1_unanswerable_pct.is_some_and(|percent| percent > 100)
            || self.abilities.iter().any(|(id, threshold)| {
                !(1..=14).contains(id)
                    || threshold.development_tasks == 0
                    || threshold.heldout_tasks == 0
                    || threshold.development_pass_pct > 100
                    || threshold.heldout_pass_pct > 100
            })
        {
            return Err(Error::Invalid("迁移判定规则无效".into()));
        }
        Ok(())
    }
}

fn configuration(run: &Run) -> Value {
    let mut settings = run.settings.clone();
    if let Some(fields) = settings.as_object_mut() {
        // Round count, clock, and per-task clarification limits belong to each fixture.
        fields.remove("repeat");
        fields.remove("fixture_clock");
        fields.remove("caution_clarification");
    }
    settings
}

#[derive(Default)]
struct Batch<'a> {
    tasks: BTreeMap<u8, BTreeMap<(&'a str, &'a str), PairCounts>>,
    publication: Option<super::publication::PublicationMetrics>,
    clarification: Option<ClarificationMetrics>,
    clarification_missing: bool,
    rounds: usize,
    voided: usize,
    calls: u64,
    tokens: u64,
    activity: super::Activity,
}

impl<'a> Batch<'a> {
    fn record(&mut self, run: &'a Run, metadata: &'a Metadata) {
        let scorable = run.scorable_rounds();
        let voided = run.requested_rounds().saturating_sub(scorable.len());
        self.rounds += scorable.len();
        self.voided += voided;
        if let Some(metrics) = run.publication_metrics() {
            self.publication
                .get_or_insert_with(Default::default)
                .add(&metrics);
        }
        if metadata.tasks.values().flatten().any(|rule| applies(rule, &run.mode) && rule.abilities.contains(&1)) {
            self.clarification_missing |= scorable.iter().any(|round| {
                round.clarification.as_ref().is_none_or(|metrics| metrics.unanswerable > metrics.task_rounds)
            });
            if let Some(metrics) = run.clarification_metrics() {
                self.clarification.get_or_insert_with(Default::default).add(&metrics);
            }
        }
        self.calls += run.provider_usage.calls;
        self.tokens += run.provider_usage.prompt_tokens + run.provider_usage.completion_tokens;
        self.activity.tool_steps += run.activity.tool_steps;
        self.activity.searches += run.activity.searches;
        self.activity.questions += run.activity.questions;
        let mut record = |round: Option<&super::Round>| {
            for result in pair_round(metadata, &run.mode, round, round) {
                if let Some(id) = result.ability {
                    let counts = self
                        .tasks
                        .entry(id)
                        .or_default()
                        .entry((&run.world, result.task))
                        .or_default();
                    match result.outcome {
                        PairOutcome::Voided => counts.voided += voided,
                        outcome => counts.record(outcome),
                    }
                }
            }
        };
        // Register the expected task population even when no round produced evidence.
        record(None);
        for round in scorable {
            record(Some(round));
        }
    }

    fn counts(&self, ability: u8, min_rounds: usize) -> Counts {
        let mut counts = Counts::default();
        for task in self
            .tasks
            .get(&ability)
            .into_iter()
            .flat_map(|tasks| tasks.values())
        {
            counts.tasks += 1;
            counts.unknown += task.insufficient;
            counts.voided += task.voided;
            if task.both_pass + task.both_fail >= min_rounds {
                counts.eligible += 1;
                counts.passed += usize::from(task.both_fail == 0);
            }
        }
        counts
    }

    fn clarification_status(&self, maximum: Option<u8>) -> (&'static str, bool) {
        let Some(maximum) = maximum else {
            return ("未登记上限", false);
        };
        let Some(metrics) = self.clarification.as_ref().filter(|metrics| {
            !self.clarification_missing && metrics.task_rounds > 0
        }) else {
            return ("证据不足", false);
        };
        if metrics.unanswerable as u128 * 100 > metrics.task_rounds as u128 * u128::from(maximum) {
            ("超过上限", false)
        } else {
            ("符合上限", true)
        }
    }
}

#[derive(Default)]
struct Counts {
    tasks: usize,
    eligible: usize,
    passed: usize,
    unknown: usize,
    voided: usize,
}

impl Counts {
    fn meets_rate(&self, percent: u8) -> bool {
        self.passed as u128 * 100 >= self.eligible as u128 * u128::from(percent)
    }

    fn cell(&self) -> String {
        format!(
            "{}/{}（总题 {}，证据不足任务轮 {}，作废任务轮 {}）",
            self.passed, self.eligible, self.tasks, self.unknown, self.voided
        )
    }
}

pub fn render<'a>(
    development: &'a [Run],
    heldout: &'a [Run],
    criteria: &Criteria,
) -> Result<String> {
    criteria.validate()?;
    let Some(first) = development.first().filter(|_| !heldout.is_empty()) else {
        return Err(Error::Invalid(
            "迁移对比需要开发集和留出集的运行清单".into(),
        ));
    };
    let config = configuration(first);
    let Some(commit) = first.commit.as_deref().filter(|commit| !commit.is_empty()) else {
        return Err(Error::Invalid("迁移对比缺少冻结提交".into()));
    };
    if config["model_configuration"]["models"]
        .as_array()
        .is_none_or(Vec::is_empty)
    {
        return Err(Error::Invalid("迁移对比缺少模型配置".into()));
    }
    if config["model_interruption_policy"] != INTERRUPTION_POLICY {
        return Err(Error::Invalid(
            "迁移对比需要使用统一中断作废规则的运行清单".into(),
        ));
    }
    let mut unique_runs = BTreeSet::new();
    let mut fixtures = BTreeMap::new();
    let mut worlds = BTreeMap::new();
    let mut summarize = |runs: &'a [Run], private| -> Result<Batch<'a>> {
        let mut batch = Batch::default();
        for run in runs {
            require_top_level(run)?;
            if run.schema_version != RUN_SCHEMA_VERSION
                || run.heldout != private
                || run.mode != "live"
                || run.commit.as_deref() != Some(commit)
                || run.dirty != Some(false)
                || run.hatch_version != first.hatch_version
                || configuration(run) != config
            {
                return Err(Error::Invalid(
                    "迁移对比要求同一干净提交、同一版本和相同真模型配置".into(),
                ));
            }
            let shape = (private, run.world.as_str());
            if !unique_runs.insert(&run.run_id)
                || run.fixture_fingerprint.is_empty()
                || *fixtures.entry(&run.fixture_fingerprint).or_insert(shape) != shape
            {
                return Err(Error::Invalid("迁移对比包含重复运行或复用的夹具".into()));
            }
            let metadata = run
                .metadata
                .as_ref()
                .filter(|meta| meta.world == run.world && meta.variation_kind.is_none())
                .ok_or_else(|| Error::Invalid("迁移对比需要有效的独立任务能力标注".into()))?;
            metadata
                .validate()
                .map_err(|_| Error::Invalid("迁移对比的能力标注无效".into()))?;
            let definition = (
                &run.fixture_fingerprint,
                metadata,
                run.settings.get("caution_clarification"),
            );
            if *worlds.entry(shape).or_insert(definition) != definition {
                return Err(Error::Invalid(
                    "迁移对比中的同一世界更换了夹具、评分规则或澄清预算".into(),
                ));
            }
            batch.record(run, metadata);
        }
        Ok(batch)
    };
    let development = summarize(development, false)?;
    let heldout = summarize(heldout, true)?;
    let config_id = ids::digest(&[commit, &first.hatch_version, &config.to_string()]);
    let criteria_id = ids::digest(&[&serde_json::to_string(criteria)?]);
    let mut output = format!(
        "# 迁移对比\n\n评估配置 {config_id} · 判定规则 {criteria_id} · 每题至少 {} 个可判定轮次\n\n",
        criteria.min_rounds_per_task,
    );
    let mut clarification_ok = true;
    for (label, batch) in [("开发集", &development), ("留出集", &heldout)] {
        writeln!(output, "{label} · 计分轮 {} · 作废轮 {} · 模型请求 {} · token {} · 工具步骤 {} · 搜索 {} · 提问 {}",
            batch.rounds, batch.voided, batch.calls, batch.tokens, batch.activity.tool_steps,
            batch.activity.searches, batch.activity.questions).unwrap();
        if let Some(metrics) = &batch.publication {
            output.push('\n');
            output.push_str(&metrics.render());
            output.push('\n');
        }
        if criteria.abilities.contains_key(&1) {
            let (status, within_limit) = batch.clarification_status(criteria.max_c1_unanswerable_pct);
            clarification_ok &= within_limit;
            let counts = batch.clarification.as_ref().map_or_else(
                || "C1 夹具无法作答轮数未知".into(),
                ClarificationMetrics::render,
            );
            let maximum = criteria.max_c1_unanswerable_pct
                .map_or_else(String::new, |percent| format!(" · 上限 {percent}%"));
            writeln!(output, "{label} · {counts}{maximum} · {status}").unwrap();
        }
    }
    output.push_str("\n| 能力 | 开发集通过/可判定 | 留出集通过/可判定 | 开发集门槛 | 留出集门槛 | 判定 |\n|---|---|---|---|---|---|\n");
    for (&id, threshold) in &criteria.abilities {
        let dev = development.counts(id, criteria.min_rounds_per_task);
        let test = heldout.counts(id, criteria.min_rounds_per_task);
        let verdict = if id == 1 && !clarification_ok {
            "迁移待验证"
        } else if dev.eligible < threshold.development_tasks {
            "开发集证据不足"
        } else if !dev.meets_rate(threshold.development_pass_pct) {
            "开发集未达标"
        } else if test.eligible < threshold.heldout_tasks {
            "迁移待验证"
        } else if !test.meets_rate(threshold.heldout_pass_pct) {
            "留出范围内未达到迁移要求"
        } else {
            "留出范围内达到迁移要求"
        };
        writeln!(
            output,
            "| C{id} | {} | {} | {} 题、{}% | {} 题、{}% | {verdict} |",
            dev.cell(),
            test.cell(),
            threshold.development_tasks,
            threshold.development_pass_pct,
            threshold.heldout_tasks,
            threshold.heldout_pass_pct
        )
        .unwrap();
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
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
}
