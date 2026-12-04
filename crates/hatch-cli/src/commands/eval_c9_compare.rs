//! Report C9 rule and judge agreement from an existing private run.

use anyhow::{ensure, Context, Result};
use hatch_eval::c9_judge::compare;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Options {
    /// 裁判运行使用的原始审批点快照 JSONL。
    #[arg(long)]
    input: PathBuf,
    /// 由 eval/c9-registration/pack.py 生成的题包清单。
    #[arg(long)]
    pack_manifest: PathBuf,
    /// 该批已完成的 judge-run.json。
    #[arg(long)]
    judge_run: PathBuf,
    /// 同批 judge-report.jsonl。
    #[arg(long)]
    judge_report: PathBuf,
    /// 私有输出目录，须为空。
    #[arg(long)]
    out: PathBuf,
}

pub fn run(options: Options) -> Result<()> {
    let result = compare::compare(
        &std::fs::read_to_string(&options.input).context("读取 C9 输入")?,
        &std::fs::read_to_string(&options.pack_manifest).context("读取 C9 题包清单")?,
        &std::fs::read_to_string(&options.judge_run).context("读取 C9 裁判清单")?,
        &std::fs::read_to_string(&options.judge_report).context("读取 C9 裁判逐例报告")?,
    )?;
    let summary = result.summary();
    super::eval_heldout::private_dir(&options.out)?;
    ensure!(
        std::fs::read_dir(&options.out)?.next().is_none(),
        "C9 双判输出目录须为空"
    );
    let exclusive = |file| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(options.out.join(file))
    };
    serde_json::to_writer_pretty(exclusive("comparison.json")?, &result)?;
    exclusive("summary.md")?.write_all(summary.as_bytes())?;
    print!("{summary}");
    Ok(())
}
