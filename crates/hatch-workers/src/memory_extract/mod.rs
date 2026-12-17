//! `memory_extract`: pull durable facts out of conversations into memory.
//!
//! The turn loop never writes memory by itself — the model may forget to
//! call `memory_add`. This worker scans sessions that gained messages since
//! its last run, asks the model (MemoryFlush workload) to extract durable
//! facts / preferences / decisions / commitments, and writes them as claims
//! with `inferred = true` and a `session:<id> seq <n>` source.
//!
//! Explicit user corrections can retire a current claim. Near matches
//! without correction evidence are proposed for review. The old claim
//! remains in history, and the per-session watermark advances only after
//! the batch is handled.

pub mod extract;

use crate::memory_flush::similarity::similarity;
use crate::outputs::{deliver, WorkerOutputs};
use crate::{make_router, record_usage, RouterFactory};
use extract::{extract_claims, sessions_with_new, user_messages};
use hatch_core::time::Timestamp;
use hatch_core::{CancelToken, Error, Result, Trust};
use hatch_llm::Router;
use hatch_memory::{Claim, MemoryStore, NewClaim};
use hatch_policy::AttentionPolicy;
use hatch_scheduler::{JobContext, JobHandler, JobOutcome};
use hatch_store::{params, Db, DbResultExt, OptionalExtension};

pub const KIND: &str = "memory_extract";
/// Same threshold memory_flush uses for "propose, don't auto-write".
pub const PROPOSE_THRESHOLD: f64 = 0.75;
const MAX_CLAIMS_PER_SESSION: usize = 20;
const MAX_CANDIDATES: usize = 16;

pub struct MemoryExtractWorker {
    pub router: Option<RouterFactory>,
    pub attention: AttentionPolicy,
}

/// An extracted claim held back because it may duplicate a current one.
#[derive(Clone, Debug, Default)]
pub struct Proposal {
    pub existing_id: String,
    pub existing_text: String,
    pub extracted_text: String,
    pub similarity: f64,
}

#[derive(Clone, Debug, Default)]
pub struct ExtractReport {
    pub sessions: usize,
    pub added: Vec<(String, String)>,
    pub proposals: Vec<Proposal>,
    pub skipped_secrets: usize,
    pub skipped_long: usize,
    /// At least one session lost its extraction call to a provider or transport failure.
    pub model_failed: bool,
    /// e.g. "没有配置模型" — work skipped, not failed.
    pub note: Option<String>,
}

fn watermark_key(session: &str) -> String {
    format!("memory_extract:seq:{session}")
}

fn watermark(db: &Db, session: &str) -> Result<i64> {
    Ok(db.meta(&watermark_key(session))?.and_then(|v| v.parse().ok()).unwrap_or(0))
}

impl MemoryExtractWorker {
    /// Extract from one session (used by the manual `hatch memory extract`
    /// command). Builds a fresh router; without a model the report just
    /// notes the skip.
    pub fn extract_session(&self, db: &Db, session: &str, now: &Timestamp, cancel: &CancelToken) -> Result<ExtractReport> {
        if db
            .conn()
            .query_row("SELECT 1 FROM sessions WHERE id = ?1", params![session], |_| Ok(()))
            .optional()
            .db()?
            .is_none()
        {
            return Err(Error::NotFound(format!("session {session}")));
        }
        let mut report = ExtractReport::default();
        match make_router(&self.router) {
            Err(why) => {
                report.note = Some(why);
                return Ok(report);
            }
            Ok(router) => {
                self.process_session(db, &router, session, now, cancel, &mut report)?;
                record_usage(db, &router, now)?;
            }
        }
        Ok(report)
    }

    /// Extract from every session with new messages (used by the scheduled
    /// job and by `hatch memory extract` without `--session`).
    pub fn extract_all(&self, db: &Db, now: &Timestamp, cancel: &CancelToken) -> Result<ExtractReport> {
        let mut report = ExtractReport::default();
        let router = match make_router(&self.router) {
            Err(why) => {
                report.note = Some(why);
                return Ok(report);
            }
            Ok(r) => r,
        };
        let sessions = sessions_with_new(db, &|id| watermark(db, id).unwrap_or(0))?;
        for (id, _) in &sessions {
            cancel.check()?;
            self.process_session(db, &router, id, now, cancel, &mut report)?;
        }
        record_usage(db, &router, now)?;
        Ok(report)
    }

    fn process_session(
        &self,
        db: &Db,
        router: &Router,
        session: &str,
        now: &Timestamp,
        cancel: &CancelToken,
        report: &mut ExtractReport,
    ) -> Result<()> {
        let since = watermark(db, session)?;
        let (messages, max) = user_messages(db, session, since)?;
        if max <= since {
            return Ok(());
        }
        let mem = MemoryStore::new(db);
        let mut candidates: Vec<Claim> = Vec::new();
        let origin = format!("chat:{session}");
        for message in &messages {
            for (claim, _) in mem.search(&message.text, 5, now)? {
                if claim.trust == Trust::Untrusted
                    && (claim.source != origin || claim.created_at != message.at)
                {
                    continue;
                }
                if !candidates.iter().any(|c| c.id == claim.id) {
                    candidates.push(claim);
                }
            }
            if candidates.len() >= MAX_CANDIDATES {
                candidates.truncate(MAX_CANDIDATES);
                break;
            }
        }
        let claims = if messages.is_empty() {
            Vec::new()
        } else {
            match extract_claims(router, &messages, &candidates, self.attention.tz, cancel) {
                Ok(claims) => claims,
                Err(e) => {
                    // Leave the watermark alone so the next run retries this session.
                    report.model_failed |= matches!(
                        &e,
                        extract::ExtractionError::Call(error) if error.is_provider_failure()
                    );
                    report.note = Some(format!("会话 {session} 提炼失败：{e}"));
                    return Ok(());
                }
            }
        };
        let mut known = mem.current(now)?;
        for c in claims.into_iter().take(MAX_CLAIMS_PER_SESSION) {
            cancel.check()?;
            let Some(message) = messages.iter().find(|m| m.seq == c.source_seq) else {
                continue;
            };
            let evidence = c.evidence.trim();
            if evidence.is_empty()
                || !message.text.contains(evidence)
                || c.subject.trim().is_empty()
                || c.text.trim().is_empty()
            {
                continue;
            }
            if c.text.chars().count() > 2000 {
                report.skipped_long += 1;
                continue;
            }
            let source = format!("session:{session} seq {}", message.seq);
            let mut claim = NewClaim {
                subject: c.subject,
                text: c.text,
                tags: c.tags,
                source,
                trust: Trust::User,
                confidence: c.confidence.unwrap_or(0.7).clamp(0.0, 1.0),
                valid_until: None,
                inferred: true,
                salience: c.salience.unwrap_or(0.5).clamp(0.0, 1.0),
            };
            let result = if let Some(old_id) = c.replaces.as_deref() {
                let Some(old) = candidates.iter().find(|old| old.id == old_id) else {
                    continue;
                };
                if old.trust != Trust::User
                    || old.created_at >= message.at
                    || old.text == claim.text
                    || !known.iter().any(|k| k.id == old.id)
                {
                    continue;
                }
                claim.subject.clone_from(&old.subject);
                let copy_id = c
                    .untrusted_copy
                    .as_deref()
                    .and_then(|id| candidates.iter().find(|c| c.id == id))
                    .filter(|copy| {
                        copy.trust == Trust::Untrusted
                            && copy.source == origin
                            && copy.created_at == message.at
                    })
                    .map(|copy| copy.id.as_str());
                mem.correct_with_copy(&old.id, &claim, copy_id, &message.at)
            } else {
                let best = known
                    .iter()
                    .map(|old| (old, similarity(&claim.text, &old.text)))
                    .max_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((old, score)) = best.filter(|(_, score)| *score >= PROPOSE_THRESHOLD) {
                    if old.source != claim.source {
                        report.proposals.push(Proposal {
                            existing_id: old.id.clone(),
                            existing_text: old.text.clone(),
                            extracted_text: claim.text,
                            similarity: (score * 100.0).round() / 100.0,
                        });
                    }
                    continue;
                }
                mem.add(&claim, now).map(|outcome| outcome.id().to_string())
            };
            match result {
                Ok(id) => {
                    known = mem.current(now)?;
                    if !report.added.iter().any(|(i, _)| *i == id) {
                        report.added.push((id, claim.text));
                    }
                }
                Err(Error::SecretRejected(_)) => report.skipped_secrets += 1,
                Err(e) => return Err(e),
            }
        }
        db.set_meta(&watermark_key(session), &max.to_string())?;
        report.sessions += 1;
        Ok(())
    }
}

pub fn render(r: &ExtractReport) -> String {
    let mut s = String::from("# 记忆提炼报告\n");
    if let Some(n) = &r.note {
        s.push_str(&format!("\n（{n}）\n"));
    }
    s.push_str(&format!("\n## 已提炼（{} 个会话，新增 {} 条）\n", r.sessions, r.added.len()));
    if r.added.is_empty() {
        s.push_str("- 无新增\n");
    }
    for (id, text) in &r.added {
        s.push_str(&format!("- [{id}] {text}\n"));
    }
    s.push_str(&format!("\n## 待你决定（与现有记忆相似，{} 组，未写入）\n", r.proposals.len()));
    if r.proposals.is_empty() {
        s.push_str("- 无\n");
    }
    for p in &r.proposals {
        s.push_str(&format!(
            "- 现有 [{}] {}\n  新提炼 {}\n  相似度 {:.2}。如确认是同一事实，用 `hatch memory correct {}` 纠正旧记录；如确认是新事实，用 `hatch memory add` 手动记下。\n",
            p.existing_id, p.existing_text, p.extracted_text, p.similarity, p.existing_id
        ));
    }
    if r.skipped_secrets > 0 || r.skipped_long > 0 {
        s.push_str(&format!("\n跳过：凭据类 {} 条，过长 {} 条。\n", r.skipped_secrets, r.skipped_long));
    }
    s
}

impl JobHandler for MemoryExtractWorker {
    fn run(&self, ctx: &JobContext) -> Result<JobOutcome> {
        let r = self.extract_all(ctx.db, &ctx.now, &ctx.cancel)?;
        let summary = format!("扫描 {} 个会话，新增 {} 条，待决定 {} 组", r.sessions, r.added.len(), r.proposals.len());
        if !r.added.is_empty() || !r.proposals.is_empty() {
            WorkerOutputs::new(ctx.db).add("memory_extract", "记忆提炼报告", &render(&r), &ctx.now)?;
            deliver(ctx.db, &self.attention, ctx.job, &format!("记忆提炼：{summary}"), &format!("worker:{}", ctx.run_id), &ctx.now)?;
        }
        ctx.db.audit("memory_extract", "report", &summary)?;
        Ok(JobOutcome::Done { summary })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/memory_extract/mod.rs"]
mod tests;
