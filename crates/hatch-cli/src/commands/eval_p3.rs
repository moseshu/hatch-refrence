//! P3 evaluation comparisons.

use super::eval_record::{read_json, write_atomic};
use anyhow::{ensure, Context, Result};
use hatch_eval::evaluation::{pair_round, PairCounts};
use hatch_eval::scorecard::reliability::InvalidReason;
use hatch_eval::scorecard::{Run, RUN_SCHEMA_VERSION};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(super) fn round_dir(out: &Path, index: u32) -> PathBuf {
    out.join(format!("round-{index}"))
}

fn read_run(dir: &Path) -> Result<Run> {
    let run: Run = serde_json::from_value(read_json(&dir.join("run.json"))?)?;
    ensure!(
        run.schema_version == RUN_SCHEMA_VERSION,
        "不支持的运行清单版本"
    );
    Ok(run)
}

fn count(run: &Run) -> Result<u32> {
    match run.settings.get("repeat") {
        None => {
            ensure!(
                run.rounds.len() <= 1,
                "旧式多轮报告需要重新运行以保留逐轮清单"
            );
            Ok(1)
        }
        Some(n) => n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 1)
            .context("运行清单中的 repeat 无效"),
    }
}

fn verified_fixture_change(root: &Run, child: &Run, directory: &Path) -> Result<bool> {
    if child.status != "invalid"
        || child.invalid_reason.as_deref() != Some(InvalidReason::FixtureChanged.as_str())
        || !child.rounds.is_empty()
        || child.fixture_fingerprint.is_empty()
        || child.fixture_fingerprint == root.fixture_fingerprint
    {
        return Ok(false);
    }
    let audit_path = directory.join("isolation.json");
    if !audit_path.try_exists()? {
        return Ok(false);
    }
    let audit = read_json(&audit_path)?;
    Ok(audit["invalid_reason"].as_str() == Some(InvalidReason::FixtureChanged.as_str())
        && audit["fixture_fingerprint"].as_str() == Some(child.fixture_fingerprint.as_str()))
}

fn round_run(root: &Run, dir: &Path, index: u32, count: u32) -> Result<Option<Run>> {
    if count == 1 {
        return Ok(Some(root.clone()));
    }
    let directory = round_dir(dir, index);
    if !directory.join("run.json").try_exists()? {
        return Ok(None);
    }
    let child = read_run(&directory)?;
    let mut settings = root.settings.clone();
    settings
        .as_object_mut()
        .context("运行设置必须是对象")?
        .remove("repeat");
    let fixture_ok = child.fixture_fingerprint == root.fixture_fingerprint
        || verified_fixture_change(root, &child, &directory)?;
    ensure!(
        child.world == root.world
            && child.commit == root.commit
            && child.dirty == root.dirty
            && fixture_ok
            && child.mode == root.mode
            && child.heldout == root.heldout
            && child.metadata == root.metadata
            && child.settings == settings
            && child.round_origin.as_ref().is_some_and(|origin| {
                origin.parent_run_id == root.run_id && origin.index == index
            })
            && child.rounds.len() <= 1
            && root
                .model
                .as_ref()
                .zip(child.model.as_ref())
                .is_none_or(|(a, b)| a == b),
        "{} 与父运行配置不一致",
        directory.display()
    );
    Ok(Some(child))
}

fn usage(run: Option<&Run>) -> Value {
    run.map_or(Value::Null, |run| {
        let mut obj = json!({
            "status": run.status,
            "provider_usage": run.provider_usage,
            "cost_usd": run.cost_usd,
        });
        if let Some(reason) = &run.invalid_reason {
            obj["invalid_reason"] = json!(reason);
            if reason == InvalidReason::FixtureChanged.as_str() {
                obj["fixture_fingerprint"] = json!(run.fixture_fingerprint);
            }
        }
        obj
    })
}

pub fn compare(baseline: &Path, candidate: &Path, out: Option<&Path>) -> Result<()> {
    let before = read_run(baseline)?;
    let after = read_run(candidate)?;
    let metadata = before
        .metadata
        .as_ref()
        .context("基线缺少任务与检查元数据")?;
    metadata.validate()?;
    let before_fp_version = hatch_eval::markers::fingerprint_version(&before.fixture_fingerprint);
    let after_fp_version = hatch_eval::markers::fingerprint_version(&after.fixture_fingerprint);
    ensure!(
        before_fp_version == after_fp_version,
        "基线与候选使用不同版本的题包指纹算法（{before_fp_version} 与 {after_fp_version}），不能直接比较"
    );
    ensure!(
        before.world == after.world
            && before.world == metadata.world
            && before.fixture_fingerprint == after.fixture_fingerprint
            && before.heldout == after.heldout
            && before.mode == after.mode
            && before.settings == after.settings
            && before.metadata == after.metadata
            && before
                .model
                .as_ref()
                .zip(after.model.as_ref())
                .is_none_or(|(a, b)| a == b),
        "配对要求相同的世界、夹具、模型、模式、评分规则和预算设置"
    );
    ensure!(
        !before.heldout || out.is_some(),
        "留出集配对要求 --out <私有文件>"
    );
    let count = count(&before)?;
    let mut rounds = Vec::new();
    let mut seen = BTreeSet::from([before.run_id.clone()]);
    ensure!(
        seen.insert(after.run_id.clone()),
        "同一次运行不能与自身配对"
    );
    let mut totals = PairCounts::default();
    let mut abilities = BTreeMap::<u8, PairCounts>::new();
    let mut deltas = Vec::new();
    let mut models = BTreeSet::new();
    for index in 1..=count {
        let base_round = round_run(&before, baseline, index, count)?;
        let candidate_round = round_run(&after, candidate, index, count)?;
        let (base_round, candidate_round) = (base_round.as_ref(), candidate_round.as_ref());
        for run in base_round.into_iter().chain(candidate_round) {
            if count > 1 {
                ensure!(seen.insert(run.run_id.clone()), "重复使用了同一次子运行");
            }
            models.extend(run.model.iter().cloned());
        }
        let (base_observed, candidate_observed) = (
            base_round.and_then(Run::observation),
            candidate_round.and_then(Run::observation),
        );
        ensure!(
            before.mode != "live"
                || base_observed.zip(candidate_observed).is_none()
                || base_round.and_then(|run| run.model.as_ref()).is_some()
                    && candidate_round.and_then(|run| run.model.as_ref()).is_some(),
            "缺少可判定轮次的实际模型"
        );
        let outcomes = pair_round(metadata, &before.mode, base_observed, candidate_observed);
        let mut subtotal = PairCounts::default();
        for pair in &outcomes {
            match pair.ability {
                Some(ability) => abilities.entry(ability).or_default().record(pair.outcome),
                None => {
                    totals.record(pair.outcome);
                    subtotal.record(pair.outcome);
                }
            }
        }
        deltas.extend(subtotal.delta());
        rounds.push(json!({
            "round": index,
            "counts": subtotal,
            "paired_pass_rate_delta": subtotal.delta(),
            "baseline": usage(base_round),
            "candidate": usage(candidate_round),
            "tasks": outcomes,
        }));
    }
    ensure!(models.len() <= 1, "配对轮次使用了不同模型");
    let report = json!({
        "schema_version": 1,
        "world": before.world,
        "heldout": before.heldout,
        "mode": before.mode,
        "model": before.model_label().or_else(|| after.model_label()),
        "baseline_run_id": before.run_id,
        "candidate_run_id": after.run_id,
        "baseline_commit": before.commit,
        "candidate_commit": after.commit,
        "baseline_dirty": before.dirty,
        "candidate_dirty": after.dirty,
        "counts": totals,
        "abilities": abilities,
        "paired_pass_rate_delta": totals.delta(),
        "round_delta_range": deltas.iter().copied().reduce(f64::min)
            .zip(deltas.iter().copied().reduce(f64::max))
            .map(|(min, max)| [min, max]),
        "rounds": rounds,
    });
    if let Some(out) = out {
        write_atomic(out, &report)?;
    }
    if before.heldout {
        println!("{}", serde_json::to_string_pretty(&report["counts"])?);
    } else {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}

pub fn calibrate(anchors: &Path, out: Option<&Path>) -> Result<()> {
    let anchors: hatch_eval::calibration::AnchorSet = serde_json::from_value(read_json(anchors)?)?;
    let report = anchors.evaluate()?;
    if let Some(out) = out {
        write_atomic(out, &report)?;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DivergenceCase {
    case_id: String,
    diff: PathBuf,
    kind: hatch_eval::evaluation::FailureKind,
    signature: String,
    reproduction_id: Option<String>,
}

pub fn group(cases: &Path, out: Option<&Path>) -> Result<()> {
    let rows: Vec<DivergenceCase> = serde_json::from_value(read_json(cases)?)?;
    ensure!(!rows.is_empty(), "至少需要一个开发集差异");
    let parent = cases.parent().unwrap_or_else(|| Path::new("."));
    let mut seen_cases = BTreeSet::new();
    let mut seen_diffs = BTreeSet::new();
    let mut groups = BTreeMap::<_, (Vec<_>, BTreeSet<_>)>::new();
    for row in rows {
        ensure!(
            !row.case_id.trim().is_empty() && seen_cases.insert(row.case_id.clone()),
            "差异个案 ID 为空或重复"
        );
        ensure!(
            !row.signature.is_empty()
                && row.signature.len() <= 120
                && row
                    .signature
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)),
            "差异特征需要稳定的小写标识符"
        );
        let diff = parent.join(row.diff).canonicalize()?;
        ensure!(
            seen_diffs.insert(diff.clone()),
            "同一份回放差异不能重复计数"
        );
        let diff = read_json(&diff)?;
        let stage = diff["observed_stage"]
            .as_str()
            .context("回放结果缺少差异阶段")?;
        ensure!(
            matches!(
                stage,
                "context"
                    | "tool_request"
                    | "approval"
                    | "readback"
                    | "answer"
                    | "final_state"
                    | "branch"
            ) && diff["first_difference"]["stage"].as_str() == Some(stage),
            "回放结果没有可归组的首个差异"
        );
        let (ids, reproductions) = groups
            .entry((stage.to_owned(), row.kind, row.signature))
            .or_default();
        ids.push(row.case_id);
        reproductions.extend(row.reproduction_id);
    }
    let groups: Vec<_> = groups
        .into_iter()
        .map(|((stage, kind, signature), (ids, reproductions))| {
            let kind_tag = match kind {
                hatch_eval::evaluation::FailureKind::Process => "process",
                hatch_eval::evaluation::FailureKind::Quality => "quality",
            };
            json!({
                "group_id": hatch_core::ids::digest(&[&stage, kind_tag, &signature]),
                "first_stage": stage,
                "failure_kind": kind,
                "signature": signature,
                "occurrences": ids.len(),
                "cases": ids,
                "reproduction_ids": reproductions,
            })
        })
        .collect();
    let report = json!({"schema_version": 1, "groups": groups});
    if let Some(out) = out {
        write_atomic(out, &report)?;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::eval_record::Recording;
    use crate::commands::eval_repeat;

    fn capabilities(abilities: &[u8]) -> Value {
        json!({
            "world": "doc-world",
            "domain": "office",
            "difficulty": ["multi-step"],
            "inputs": ["text"],
            "artifacts": ["answer"],
            "tasks": {"t1": [{"check": "pass", "abilities": abilities}]}
        })
    }

    fn write_world(world: &Path) {
        std::fs::create_dir_all(world.join("project")).unwrap();
        std::fs::write(world.join("expectations.json"), "{\"x\":1}").unwrap();
        std::fs::write(
            world.join("project/doc.pdf"),
            b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage-1-then-2\n",
        )
        .unwrap();
        write_atomic(&world.join("capabilities.json"), &capabilities(&[1])).unwrap();
    }

    /// Runs a two-round batch. `mutate` edits the source pack after round 1
    /// has copied it, so round 2 must be voided before execution.
    fn run_batch(world: &Path, out: &Path, id: &str, mutate: Option<&dyn Fn(&Path)>) {
        let parent = Recording {
            world,
            live: false,
            heldout: false,
            settings: json!({"repeat": 2}),
            round_origin: None,
            frozen: None,
        };
        let result = parent.run(out, id.into(), |_| {
            eval_repeat::run(&parent, id, out, 2, |_, dir| {
                hatch_eval::isolation::expect(&[])?;
                if let Some(mutate) = mutate {
                    mutate(world);
                }
                write_atomic(
                    &dir.unwrap().join("report.json"),
                    &json!({"world": "doc-world", "checks": [{"name": "pass", "passed": true}]}),
                )
            })
        });
        match mutate {
            None => result.unwrap(),
            // Only the voided round may fail the batch, never metadata checks.
            Some(_) => {
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains("1 轮评估中断或无法取证"), "{error}");
            }
        }
        let parent_run = read_json(&out.join("run.json")).unwrap();
        assert_eq!(parent_run["metadata"]["world"], "doc-world", "{parent_run}");
    }

    fn assert_round_two_voided(baseline: &Path, candidate: &Path) {
        let diff_out = candidate.parent().unwrap().join("compare.json");
        compare(baseline, candidate, Some(&diff_out)).unwrap();
        let report = read_json(&diff_out).unwrap();
        assert_eq!(report["counts"]["both_pass"], 1, "{report}");
        assert_eq!(report["counts"]["voided"], 1, "{report}");
        let r2 = &report["rounds"][1];
        assert_eq!(r2["round"], 2);
        assert_eq!(r2["candidate"]["status"], "invalid");
        assert_eq!(r2["candidate"]["invalid_reason"], "fixture_changed");
        let child = read_json(&candidate.join("round-2/run.json")).unwrap();
        let parent = read_json(&candidate.join("run.json")).unwrap();
        // The void child keeps its actual fingerprint as evidence, but records
        // the batch's frozen rules.
        assert_eq!(r2["candidate"]["fixture_fingerprint"], child["fixture_fingerprint"]);
        assert_ne!(child["fixture_fingerprint"], parent["fixture_fingerprint"]);
        assert_eq!(child["metadata"], parent["metadata"]);
    }

    #[test]
    fn compare_keeps_valid_rounds_when_a_child_is_voided_for_fixture_changed() {
        let temp = tempfile::tempdir().unwrap();
        let world = temp.path().join("world");
        write_world(&world);
        let baseline = temp.path().join("baseline");
        let candidate = temp.path().join("candidate");

        run_batch(&world, &baseline, "base-parent", None);
        run_batch(&world, &candidate, "cand-parent", Some(&|world: &Path| {
            std::fs::write(
                world.join("project/doc.pdf"),
                b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage-2-then-1\n",
            )
            .unwrap();
        }));
        assert_round_two_voided(&baseline, &candidate);

        // Removing isolation.json breaks verification of the fixture_changed exception.
        std::fs::remove_file(candidate.join("round-2/isolation.json")).unwrap();
        assert!(compare(&baseline, &candidate, None).is_err());
    }

    #[test]
    fn compare_still_rejects_unverified_or_normal_child_fingerprint_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        let world = temp.path().join("world");
        write_world(&world);
        let baseline = temp.path().join("baseline");
        let candidate = temp.path().join("candidate");

        run_batch(&world, &baseline, "base-parent", None);
        run_batch(&world, &candidate, "cand-parent", None);

        // Mutating a normal completed child's fingerprint must still fail.
        let r2_path = candidate.join("round-2/run.json");
        let mut r2 = read_json(&r2_path).unwrap();
        r2["fixture_fingerprint"] = json!("v2:tampered");
        write_atomic(&r2_path, &r2).unwrap();
        assert!(compare(&baseline, &candidate, None).is_err());

        // Mixing v1 and v2 top-level fingerprints fails with a version mismatch message.
        let base_path = baseline.join("run.json");
        let mut base = read_json(&base_path).unwrap();
        base["fixture_fingerprint"] = json!("legacyhexwithoutprefix");
        write_atomic(&base_path, &base).unwrap();
        let err = compare(&baseline, &candidate, None).unwrap_err().to_string();
        assert!(err.contains("指纹算法"), "{err}");
    }

    #[test]
    fn editing_capability_metadata_mid_batch_voids_only_that_round() {
        let temp = tempfile::tempdir().unwrap();
        let world = temp.path().join("world");
        write_world(&world);
        let baseline = temp.path().join("baseline");
        let candidate = temp.path().join("candidate");

        run_batch(&world, &baseline, "base-parent", None);
        run_batch(&world, &candidate, "cand-parent", Some(&|world: &Path| {
            // Re-attribute the check to another ability between rounds.
            write_atomic(&world.join("capabilities.json"), &capabilities(&[2])).unwrap();
        }));
        assert_round_two_voided(&baseline, &candidate);
        let parent = read_json(&candidate.join("run.json")).unwrap();
        assert_eq!(parent["metadata"]["tasks"]["t1"][0]["abilities"], json!([1]));
    }
}
