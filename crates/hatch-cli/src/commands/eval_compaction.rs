//! `hatch eval --world eval/worlds/compaction-basic`

use crate::app::{App, Limits};
use crate::commands::eval::{write_report, Output};
use crate::commands::eval_record::check_failure;
use anyhow::Result;
use hatch_eval::compaction::{readback, run_compaction_eval, CompactionWorld, CpMode};
use std::path::Path;

pub(super) fn run_compaction(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
) -> Result<()> {
    let router = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        Some(
            app.router(Limits {
                max_calls,
                max_tokens: Some(max_tokens),
                reasoning_effort,
            })
            .map(hatch_eval::recording::attach)?,
        )
    } else {
        None
    };
    let mode = router
        .as_ref()
        .map_or(CpMode::Pipeline, |router| CpMode::Live { router });
    let (json, markdown, failed) = if readback::is_world(dir) {
        let report = readback::run(dir, mode)?;
        (
            serde_json::to_string_pretty(&report)?,
            report.render_markdown(),
            report.failed_checks(),
        )
    } else {
        let w = CompactionWorld::load(dir)?;
        let report = run_compaction_eval(&w, mode)?;
        (
            serde_json::to_string_pretty(&report)?,
            report.render_markdown(),
            report.checks.len() - report.passed(),
        )
    };
    write_report(out, json, &markdown)?;
    if failed > 0 {
        return Err(check_failure(format!("{failed} 项检查未通过")));
    }
    Ok(())
}
