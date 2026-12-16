//! Scorecard, seeded fixture generation, and offline differential replay.

use super::eval_record::{read_json, run_recorded};
use anyhow::{bail, ensure, Context, Result};
use hatch_eval::recording::Exchange;
use hatch_eval::replay::{compare, Tape};
use hatch_eval::scorecard::{self, Run};
use hatch_eval::weblive::{run_web_eval, WebWorld, WlMode};
use serde_json::json;
use std::path::{Path, PathBuf};

pub fn outcomes(path: &Path, out: Option<&Path>) -> Result<()> {
    let batch = serde_json::from_value(read_json(path)?)?;
    let text = scorecard::reliability::render(&batch)?;
    if let Some(path) = out {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?
            .write_all(text.as_bytes())?;
    }
    print!("{text}");
    Ok(())
}

pub fn scorecard(runs: &[PathBuf], out: Option<&Path>, by_model: bool) -> Result<()> {
    let manifests = runs
        .iter()
        .map(|dir| {
            serde_json::from_value::<Run>(read_json(&dir.join("run.json"))?)
                .with_context(|| format!("运行目录缺少 P1 清单：{}", dir.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    let text = if by_model {
        scorecard::render_by_model(&manifests)?
    } else {
        scorecard::render(&manifests)?
    };
    if let Some(path) = out {
        std::fs::write(path, &text)?;
    }
    print!("{text}");
    Ok(())
}

pub fn transfer(
    development: &[PathBuf],
    heldout: &[PathBuf],
    criteria: &Path,
    out: Option<&Path>,
) -> Result<()> {
    let load = |dirs: &[PathBuf], label| -> Result<Vec<Run>> {
        dirs.iter()
            .map(|dir| {
                read_json(&dir.join("run.json"))
                    .and_then(|value| Ok(serde_json::from_value(value)?))
                    .map_err(|_| anyhow::anyhow!("{label}运行清单不可读或格式无效"))
            })
            .collect()
    };
    let criteria = read_json(criteria)
        .and_then(|value| Ok(serde_json::from_value(value)?))
        .map_err(|_| anyhow::anyhow!("迁移判定规则不可读或 JSON 格式无效"))?;
    let text = scorecard::transfer::render(
        &load(development, "开发集")?,
        &load(heldout, "留出集")?,
        &criteria,
    )?;
    if let Some(path) = out {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?
            .write_all(text.as_bytes())?;
    }
    print!("{text}");
    Ok(())
}

pub fn variant(template: &Path, output: &Path, seed: u64) -> Result<()> {
    let digest = hatch_eval::variant::generate(template, output, seed)?;
    println!(
        "评估世界：{}\n指纹：{digest}",
        output.join("world").display()
    );
    Ok(())
}

fn trace(dir: &Path) -> Result<Vec<Exchange>> {
    Ok(serde_json::from_value(read_json(
        &dir.join("model-trace.json"),
    )?)?)
}

pub fn replay(world: &Path, baseline: &Path, out: &Path, expect: &str) -> Result<()> {
    const STAGES: &[&str] = &[
        "identical",
        "context",
        "tool_request",
        "approval",
        "readback",
        "answer",
        "final_state",
        "branch",
    ];
    ensure!(
        STAGES.contains(&expect),
        "--expect-stage 取值：{}",
        STAGES.join(", ")
    );
    let manifest: Run = serde_json::from_value(read_json(&baseline.join("run.json"))?)?;
    ensure!(
        manifest.schema_version == scorecard::RUN_SCHEMA_VERSION
            && manifest.status != "invalid"
            && manifest.mode == "pipeline"
            && !manifest.heldout
            && manifest.settings.get("repeat").is_none()
            && manifest.world == "web-live",
        "差分回放当前要求 web-live 的公开 pipeline 基线"
    );
    hatch_eval::isolation::preflight(world)?;
    let web_world = WebWorld::load(world)?;
    let baseline_fp_version = hatch_eval::markers::fingerprint_version(&manifest.fixture_fingerprint);
    ensure!(
        baseline_fp_version == hatch_eval::markers::FINGERPRINT_VERSION,
        "基线使用旧版题包指纹算法（{baseline_fp_version}），与当前版本（{}）不兼容，请重新生成基线",
        hatch_eval::markers::FINGERPRINT_VERSION
    );
    ensure!(
        web_world.spec.name == "web-live"
            && hatch_eval::markers::fingerprint(world)? == manifest.fixture_fingerprint,
        "回放要求相同的 web-live 夹具指纹"
    );
    let clock = manifest.settings["fixture_clock"]
        .as_str()
        .context("基线缺少冻结的夹具时钟")?
        .to_owned();

    let baseline_trace = trace(baseline)?;
    let baseline_report = read_json(&baseline.join("report.json"))?;
    let tape = Tape::new(baseline_trace.clone())?;
    let result = run_recorded(world, out, false, false, manifest.settings, |snapshot| {
        hatch_eval::isolation::probe_boundary()?;
        let mut web_world = WebWorld::load(snapshot)?;
        web_world.spec.now = clock;
        let report = run_web_eval(&web_world, WlMode::PipelineReplay(tape.model.clone()))?;
        std::fs::write(out.join("report.json"), serde_json::to_vec_pretty(&report)?)?;
        std::fs::write(out.join("report.md"), report.render_markdown())?;
        Ok(())
    });
    if result.is_err() && read_json(&out.join("run.json")).is_ok_and(|v| v["status"] == "invalid") {
        return result;
    }
    let candidate_trace = trace(out)?;
    let candidate_report = if out.join("report.json").exists() {
        read_json(&out.join("report.json"))?
    } else {
        serde_json::Value::Null
    };
    let divergence = tape.divergence();
    let difference = compare(
        (baseline, &baseline_trace, &baseline_report),
        (out, &candidate_trace, &candidate_report),
        divergence,
    )?;
    let observed_stage = difference
        .as_ref()
        .map(|diff| diff.stage)
        .unwrap_or("identical");
    let report = json!({
        "first_difference": difference,
        "observed_stage": observed_stage,
        "expected_stage": expect,
        "matches_expectation": observed_stage == expect,
        "incomparable_from_request": divergence.map(|index| index + 1),
    });
    let rendered = serde_json::to_string_pretty(&report)?;
    std::fs::write(out.join("diff.json"), &rendered)?;
    println!("{rendered}");
    result?;
    if observed_stage != expect {
        bail!("差分发生在 {observed_stage}，预期为 {expect}");
    }
    Ok(())
}
