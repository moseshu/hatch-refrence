//! Independent executions of the normal world dispatcher.

use super::eval_record::{check_failure, is_check_failure, read_json, write_atomic, Frozen, Recording};
use anyhow::{bail, Context, Result};
use hatch_core::ids;
use hatch_eval::evaluation::repeat_checks;
use hatch_eval::scorecard::{Round, RoundOrigin, Run};
use serde_json::json;
use std::path::{Path, PathBuf};

pub(super) fn run(
    parent: &Recording<'_>,
    parent_run_id: &str,
    out: &Path,
    count: u32,
    execute: impl Fn(&Path, Option<PathBuf>) -> Result<()>,
) -> Result<()> {
    let mut settings = parent.settings.clone();
    settings
        .as_object_mut()
        .expect("eval settings are an object")
        .remove("repeat");
    // The parent reserved its manifest with the fingerprint and capability
    // metadata taken when the batch started. Every round executes exactly that
    // pack, and the batch is aggregated under exactly those rules.
    let parent_manifest: Run = serde_json::from_value(read_json(&out.join("run.json"))?)
        .context("多轮父运行清单无法解析")?;
    anyhow::ensure!(
        parent_manifest.run_id == parent_run_id && !parent_manifest.fixture_fingerprint.is_empty(),
        "多轮父运行清单与当前批次不符或缺少冻结的题包指纹"
    );
    let batch = Frozen {
        fingerprint: parent_manifest.fixture_fingerprint,
        metadata: parent_manifest.metadata,
    };
    let frozen = batch.fingerprint.clone();
    let mut observations: Vec<Option<Round>> = Vec::new();
    let mut runs = Vec::new();
    let mut interrupted = 0;
    let mut not_passed = 0;
    let mut models = std::collections::BTreeSet::new();
    let mut report_world = None;

    for index in 1..=count {
        let directory = super::eval_p3::round_dir(out, index);
        let child = Recording {
            world: parent.world,
            live: parent.live,
            heldout: parent.heldout,
            settings: settings.clone(),
            round_origin: Some(RoundOrigin {
                parent_run_id: parent_run_id.to_owned(),
                index,
            }),
            frozen: Some(batch.clone()),
        };
        let execution = child.run(&directory, ids::random_id("eval"), |snapshot| {
            execute(snapshot, Some(directory.clone()))
        });
        let manifest = read_json(&directory.join("run.json"))
            .and_then(|value| Ok(serde_json::from_value::<Run>(value)?));
        let mut status = "interrupted";
        let mut observation = None;
        let mut entry = json!({"round": index});
        // Checked again when merging: a round on any other pack is never scored.
        let changed = manifest.as_ref().is_ok_and(|m| m.fixture_fingerprint != frozen);
        if let Ok(manifest) = manifest.as_ref() {
            status = manifest.status.as_str();
            report_world = Some(manifest.world.clone());
            models.extend(manifest.model.iter().cloned());
            observation = manifest.observation().cloned().filter(|_| !changed);
            entry["run_id"] = json!(manifest.run_id);
            entry["provider_usage"] = json!(manifest.provider_usage);
            entry["cost_usd"] = json!(manifest.cost_usd);
            entry["manifest"] = json!(format!("round-{index}/run.json"));
        }
        if changed {
            status = "fixture_changed";
        }
        entry["status"] = json!(status);
        entry["checks_passed"] = json!(observation
            .as_ref()
            .map(|round| { round.verdicts().filter(|(_, v)| *v == Some(true)).count() }));
        entry["checks_total"] = json!(observation.as_ref().map(|round| round.checks.len()));
        if let Some(error) = execution
            .as_ref()
            .err()
            .filter(|error| !is_check_failure(error))
            .or_else(|| manifest.as_ref().err())
        {
            entry["error"] = json!(hatch_core::secrets::redact(&format!("{error:#}")));
            interrupted += 1;
        } else if changed {
            entry["error"] = json!("本轮题包指纹与批次冻结指纹不一致，拒绝合并计分");
            interrupted += 1;
        } else if observation.is_none() {
            interrupted += 1;
        }
        if execution.is_err() || status != "completed" {
            not_passed += 1;
        }
        runs.push(entry);
        observations.push(observation);
    }
    let metadata = batch.metadata.clone();
    let mode = if parent.live { "live" } else { "pipeline" };
    let checks = repeat_checks(&observations, metadata.as_ref(), mode);
    let mut markdown = format!(
        "# 多轮评估\n\n执行 {count} 轮，全部检查通过 {} 轮，中断 {interrupted} 轮。\n",
        count - not_passed,
    );
    if !parent.heldout {
        if let Some(meta) = &metadata {
            let rounds: Vec<_> = observations.iter().flatten().cloned().collect();
            markdown.push_str(&hatch_eval::scorecard::reliability::checks(
                meta, mode, &rounds, count as usize,
            ));
        }
        if let Some(metrics) = hatch_eval::scorecard::publication::aggregate(
            observations.iter().flatten().filter_map(|round| round.publication.as_ref()),
        ) {
            markdown.push('\n');
            markdown.push_str(&metrics.render());
        }
        markdown.push_str("\n| 检查 | 通过 | 失败 | 证据不足 | 缺失 | 通过率范围 |\n|---|---:|---:|---:|---:|---:|\n");
        for (name, stat) in &checks {
            let range = match stat.pass_range {
                Some([min, max]) => format!("{:.0}%–{:.0}%", min * 100.0, max * 100.0),
                None => "—".into(),
            };
            markdown.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} |\n",
                name.replace('|', "\\|"),
                stat.passed,
                stat.failed,
                stat.insufficient,
                stat.missing,
                range,
            ));
        }
    }
    let report = json!({
        "world": report_world,
        "model": (models.len() == 1).then(|| models.iter().next()).flatten(),
        "requested_rounds": count,
        "round_runs": runs,
        "checks": checks,
        "recorded_rounds": observations.into_iter().flatten().collect::<Vec<_>>(),
    });
    write_atomic(&out.join("report.json"), &report)?;
    std::fs::write(out.join("report.md"), &markdown)?;
    if !parent.heldout {
        print!("{markdown}");
    }
    if models.len() > 1 {
        bail!("重复运行的模型发生变化");
    }
    if interrupted > 0 {
        bail!("{interrupted} 轮评估中断或无法取证");
    }
    if not_passed > 0 {
        return Err(check_failure(format!("{not_passed} 轮评估有未通过的检查")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leak_voids_only_its_own_round() {
        let temp = tempfile::tempdir().unwrap();
        let world = temp.path().join("world");
        let out = temp.path().join("out");
        std::fs::create_dir(&world).unwrap();
        std::fs::write(world.join("expectations.json"), "{}").unwrap();
        let parent = Recording {
            world: &world, live: false, heldout: false,
            settings: json!({"repeat":2}), round_origin: None, frozen: None,
        };
        let seen = std::cell::RefCell::new(std::collections::BTreeSet::new());
        let result = parent.run(&out, "parent".into(), |_| {
            run(&parent, "parent", &out, 2, |snapshot, dir| {
                let envelope = read_json(&snapshot.join("expectations.json"))?;
                let marker = envelope["canary"].as_str().unwrap().to_owned();
                assert!(seen.borrow_mut().insert(marker.clone()));
                hatch_eval::isolation::expect(&[])?;
                if seen.borrow().len() == 1 {
                    std::thread::spawn(move || {
                        hatch_core::audit::observe("tool.result", &marker);
                    }).join().unwrap();
                }
                write_atomic(&dir.unwrap().join("report.json"),
                    &json!({"world":"world","checks":[{"name":"pass","passed":true}]}))
            })
        });
        assert!(result.is_err());
        let aggregate = read_json(&out.join("run.json")).unwrap();
        assert_eq!(aggregate["rounds"].as_array().unwrap().len(), 1);
        let invalid = read_json(&out.join("round-1/run.json")).unwrap();
        assert_eq!(invalid["invalid_reason"], "canary_leak");
        assert_eq!(invalid["checks_total"], 0);
        let ok = read_json(&out.join("round-2/run.json")).unwrap();
        assert_eq!(ok["status"], "completed");
        assert_eq!(ok["checks_passed"], 1);
        assert_eq!(ok["fixture_fingerprint"], invalid["fixture_fingerprint"]);
    }

    #[test]
    fn a_pack_edited_mid_batch_is_never_merged() {
        let temp = tempfile::tempdir().unwrap();
        let world = temp.path().join("world");
        let out = temp.path().join("out");
        std::fs::create_dir(&world).unwrap();
        std::fs::write(world.join("expectations.json"), "{\"x\":1}").unwrap();
        let parent = Recording {
            world: &world, live: false, heldout: false,
            settings: json!({"repeat":2}), round_origin: None, frozen: None,
        };
        let result = parent.run(&out, "parent".into(), |_| {
            run(&parent, "parent", &out, 2, |_, dir| {
                hatch_eval::isolation::expect(&[])?;
                // Edit the source after the first round has copied it.
                std::fs::write(world.join("expectations.json"), "{\"x\":2}").unwrap();
                write_atomic(&dir.unwrap().join("report.json"),
                    &json!({"world":"world","checks":[{"name":"pass","passed":true}]}))
            })
        });
        assert!(result.is_err());
        let frozen = read_json(&out.join("run.json")).unwrap()["fixture_fingerprint"].clone();
        let first = read_json(&out.join("round-1/run.json")).unwrap();
        assert_eq!(first["status"], "completed");
        assert_eq!(first["fixture_fingerprint"], frozen);
        let second = read_json(&out.join("round-2/run.json")).unwrap();
        assert_eq!(second["status"], "invalid");
        assert_eq!(second["invalid_reason"], "fixture_changed");
        assert_ne!(second["fixture_fingerprint"], frozen);
        assert!(!out.join("round-2/report.json").exists());
        let aggregate = read_json(&out.join("report.json")).unwrap();
        assert_eq!(aggregate["recorded_rounds"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_binary_asset_edited_mid_batch_voids_the_affected_round() {
        let temp = tempfile::tempdir().unwrap();
        let world = temp.path().join("world");
        let out = temp.path().join("out");
        std::fs::create_dir_all(world.join("project")).unwrap();
        std::fs::write(world.join("expectations.json"), "{\"x\":1}").unwrap();
        let pdf = world.join("project/document.pdf");
        std::fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage1-page2\n").unwrap();
        let parent = Recording {
            world: &world, live: false, heldout: false,
            settings: json!({"repeat":2}), round_origin: None, frozen: None,
        };
        let result = parent.run(&out, "parent".into(), |_| {
            run(&parent, "parent", &out, 2, |_, dir| {
                hatch_eval::isolation::expect(&[])?;
                // Swap PDF bytes after round 1 copied the original fixture.
                std::fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage2-page1\n").unwrap();
                write_atomic(&dir.unwrap().join("report.json"),
                    &json!({"world":"world","checks":[{"name":"pass","passed":true}]}))
            })
        });
        assert!(result.is_err());
        let frozen = read_json(&out.join("run.json")).unwrap()["fixture_fingerprint"].clone();
        assert!(frozen.as_str().unwrap().starts_with("v2:"));
        let first = read_json(&out.join("round-1/run.json")).unwrap();
        assert_eq!(first["status"], "completed");
        assert_eq!(first["fixture_fingerprint"], frozen);
        let second = read_json(&out.join("round-2/run.json")).unwrap();
        assert_eq!(second["status"], "invalid");
        assert_eq!(second["invalid_reason"], "fixture_changed");
        assert_ne!(second["fixture_fingerprint"], frozen);
        assert_eq!(second["provider_usage"]["calls"], 0);
        assert!(!out.join("round-2/report.json").exists());
        let aggregate = read_json(&out.join("report.json")).unwrap();
        assert_eq!(aggregate["recorded_rounds"].as_array().unwrap().len(), 1);
    }
}
