//! `memory_synthesis` (P3): summarise the claim bank into one "current
//! understanding" document, once a night.
//!
//! Runs at 02:30 — after midnight while the user is asleep, and clear of
//! the other two nightly model jobs (03:15 `memory_flush`, 04:00
//! `memory_extract`) so three model calls never contend. The one-night
//! lag on that night's extraction is fine: the document is a stable
//! overview, not the retrieval path — fresh claims still surface directly
//! through BM25 recall the next day.
//!
//! The document is a **read-only summary of the claims**: it never becomes
//! a claim, never changes salience, and is overwritten in full each run
//! (only the latest copy is kept). A failed run keeps the previous
//! document — the store is only written after a successful model call
//! and render, so a half-written document is impossible. The agent
//! injects the document at the start of every turn (stable prefix, right
//! after the behaviour spec), so the model always starts from an
//! up-to-date picture of the user.

pub mod synthesize;

use crate::{make_router, record_usage, RouterFactory};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{CancelToken, Result};
use hatch_memory::{SynthesisDoc};
use hatch_scheduler::{JobContext, JobHandler, JobOutcome};
use hatch_store::Db;
use synthesize::{gather_input, load, render, store, synthesize_sections};

pub const KIND: &str = "memory_synthesis";
/// Without `--force`, do not re-synthesise within this long of the last
/// one. The scheduled job runs once a day; the guard stops duplicate
/// model calls when the command is run twice by hand.
pub const MIN_INTERVAL: chrono::Duration = chrono::Duration::hours(12);

pub struct MemorySynthesisWorker {
    pub router: Option<RouterFactory>,
}

#[derive(Clone, Debug, Default)]
pub struct SynthReport {
    /// A new document was stored.
    pub generated: bool,
    /// Skipped by the recency guard (run again with `--force`).
    pub skipped_recent: bool,
    /// Claims that went into the document (0 when nothing was generated).
    pub source_claims: usize,
    /// e.g. "没有配置模型" — work skipped, not failed.
    pub note: Option<String>,
}

impl MemorySynthesisWorker {
    /// Generate (or skip) one synthesis. Never fails the run for a missing
    /// model or a model error — the previous document stays in place and
    /// the reason lands in `report.note`.
    pub fn synthesize(&self, db: &Db, now: &Timestamp, cancel: &CancelToken, force: bool) -> Result<SynthReport> {
        let mut report = SynthReport::default();
        if !force {
            if let Some(prev) = load(db)? {
                // A correction after the last synthesis makes the
                // document stale: regenerate now instead of waiting
                // out the 12-hour interval, so the correction
                // propagates instead of sitting behind a stale doc.
                if prev.stale.is_none() && *now - prev.generated_at < MIN_INTERVAL {
                    report.skipped_recent = true;
                    report.note = Some(format!(
                        "已在 {} 生成过，用 `hatch memory synthesize --force` 重新生成",
                        to_rfc3339(&prev.generated_at)
                    ));
                    return Ok(report);
                }
            }
        }
        let input = gather_input(db, now)?;
        if input.source_claims == 0 {
            report.note = Some("没有记忆可综合".into());
            return Ok(report);
        }
        let router = match make_router(&self.router) {
            Err(why) => {
                report.note = Some(why);
                return Ok(report);
            }
            Ok(r) => r,
        };
        let sections = match synthesize_sections(&router, &input, cancel) {
            Ok(s) => s,
            Err(e) => {
                // Model or parse failure: keep the previous document.
                report.note = Some(format!("综合失败：{e}，保留上一份"));
                return Ok(report);
            }
        };
        let doc = SynthesisDoc { content: render(&sections), generated_at: *now, source_claims: input.source_claims, stale: None };
        store(db, &doc)?;
        record_usage(db, &router, now)?;
        report.generated = true;
        report.source_claims = input.source_claims;
        Ok(report)
    }
}

impl JobHandler for MemorySynthesisWorker {
    fn run(&self, ctx: &JobContext) -> Result<JobOutcome> {
        let r = self.synthesize(ctx.db, &ctx.now, &ctx.cancel, false)?;
        let summary = if r.generated {
            format!("已综合 {} 条记忆", r.source_claims)
        } else {
            format!("未生成（{}）", r.note.as_deref().unwrap_or("跳过"))
        };
        ctx.db.audit("memory_synthesis", "report", &summary)?;
        Ok(JobOutcome::Done { summary })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/memory_synthesis/mod.rs"]
mod tests;
