//! Wiring the scheduler: built-in workers with their dependencies.

use crate::app::{build_router, App, Limits};
use anyhow::Result;
use hatch_core::Error;
use hatch_policy::{Notifier, Priority};
use hatch_scheduler::{DaemonPaths, Engine, FnHandler, JobContext, JobOutcome, JobStore, NewJob};
use hatch_tools::builtin::add_general_tools;
use hatch_workers::{
    brief, memory_extract, memory_flush, memory_synthesis, BriefWorker, MemoryExtractWorker,
    MemoryFlushWorker, MemorySynthesisWorker, PromptWorker, RouterFactory,
};
use hatch_goals::FeedWorker;
use std::sync::Arc;

/// Job kind that runs a stored prompt as one agent turn. This is the
/// generic kind the `schedule_create` tool targets by default: the
/// prompt is data, the handler knows nothing about any particular
/// job's purpose.
pub const PROMPT_KIND: &str = hatch_tools::builtin::schedule::PROMPT_KIND;

/// Kinds an earlier version ran itself. A job of one stays the user's to
/// remove; its runs are skipped with the reason, never failed.
const RETIRED_KINDS: [&str; 2] = ["triage_sync", "weekly_report"];

fn retired(ctx: &JobContext) -> hatch_core::Result<JobOutcome> {
    Ok(JobOutcome::Skipped {
        reason: format!(
            "{} 已不再内置：请删除这个任务；需要同样的结果，可启用对应的 MCP 连接器后新建 {PROMPT_KIND} 任务",
            ctx.job.kind
        ),
    })
}

/// Every job kind that can be created, in registration order. The
/// `create_job` executor validates against this list, so an approved
/// payload can never create a job nothing can run.
pub fn job_kinds() -> Vec<String> {
    [
        brief::KIND,
        memory_flush::KIND,
        memory_extract::KIND,
        memory_synthesis::KIND,
        hatch_agent::worker::KIND,
        hatch_goals::FEED_KIND,
        PROMPT_KIND,
    ]
    .iter()
    .map(|k| k.to_string())
    .collect()
}

/// Builds a fresh router (fresh call budget) for every job run, or `None`
/// when no model is configured at all.
pub fn router_factory(app: &App) -> Option<RouterFactory> {
    if app.config.resolved_models().is_empty() {
        return None;
    }
    let (config, home) = (app.config.clone(), app.home.clone());
    let limits = Limits {
        max_calls: Some(app.config.scheduler.max_calls_per_job),
        max_tokens: app.config.limits.max_tokens,
        reasoning_effort: app.config.limits.effective_reasoning_effort(),
    };
    Some(Arc::new(move || {
        build_router(&config, &home, limits.clone()).map_err(|e| Error::Config(format!("{e:#}")))
    }))
}

pub fn daemon_paths(app: &App) -> DaemonPaths {
    DaemonPaths::in_dir(&app.home)
}

/// The engine with every built-in job kind registered.
pub fn engine(app: &App) -> Result<Engine<'_>> {
    let router = router_factory(app);
    let attention = app.attention();
    let brief = BriefWorker {
        router: router.clone(),
        attention: attention.clone(),
        user_name: app.config.user.name.clone(),
        sources: vec![],
    };
    let flush = MemoryFlushWorker {
        router,
        attention: attention.clone(),
    };
    let extract = MemoryExtractWorker {
        router: router_factory(app),
        attention: attention.clone(),
    };
    let synthesis = MemorySynthesisWorker {
        router: router_factory(app),
    };
    let compaction = hatch_agent::worker::CompactionWorker {
        router: router_factory(app),
    };
    let feed = FeedWorker {
        router: router_factory(app),
        attention: attention.clone(),
        user_name: app.config.user.name.clone(),
        sources: vec![],
        prompt: app.config.feed.prompt.clone(),
    };
    // agent_prompt: the same tool surface as a chat turn (general +
    // artifact + skill tools, skill allowlist applied), no delegation.
    let general = app.general_tools(None)?;
    let mut prompt_tools = add_general_tools(app.base_tools(), &general);
    for t in app.artifact_tools() {
        prompt_tools = prompt_tools.with(t);
    }
    let skill_reg = Arc::new(app.skill_registry());
    prompt_tools =
        hatch_tools::builtin::skills::add_skill_tools(prompt_tools, skill_reg, &app.home);
    let active = app.active_skills();
    let mut skill_tools: Option<Vec<String>> = None;
    if !active.is_empty() {
        let mut allowed: Vec<String> = Vec::new();
        for s in &active {
            for t in &s.tools {
                if !allowed.contains(t) {
                    allowed.push(t.clone());
                }
            }
        }
        if !allowed.is_empty() {
            skill_tools = Some(allowed.clone());
            let mut keep: Vec<&str> = allowed.iter().map(String::as_str).collect();
            keep.extend(["list_skills", "load_skill"]);
            prompt_tools = prompt_tools.filtered(&keep);
        }
    }
    let skill_bodies: Vec<String> = active
        .iter()
        .map(|s| format!("技能 {}：\n{}", s.name, s.body))
        .collect();
    let prompt_worker = PromptWorker {
        router: router_factory(app),
        policy: app.policy()?.config,
        executors: Arc::new(app.executors()?),
        tools: prompt_tools,
        attention: attention.clone(),
        user_name: app.config.user.name.clone(),
        user_email: app.user_email(),
        max_steps: app.config.agent.max_steps,
        max_tokens: app.config.limits.max_tokens,
        skills: skill_bodies,
        skill_tools,
    };
    let tz = app.tz;
    let notice_attention = attention;
    let home = app.home.clone();
    // 0 in config means "not set": fall back to the default instead of
    // disabling heartbeats (0 disables the thread only via the builder,
    // for tests).
    let heartbeat_secs = if app.config.tasks.heartbeat_secs == 0 {
        hatch_scheduler::DEFAULT_HEARTBEAT_SECS
    } else {
        app.config.tasks.heartbeat_secs
    };
    let engine = Engine::new(&app.db, app.tz)
        .with_grace(chrono::Duration::minutes(
            app.config.scheduler.grace_minutes.max(0),
        ))
        .with_heartbeat_secs(heartbeat_secs)
        .register(brief::KIND, Arc::new(brief))
        .register(memory_flush::KIND, Arc::new(flush))
        .register(memory_extract::KIND, Arc::new(extract))
        .register(memory_synthesis::KIND, Arc::new(synthesis))
        .register(hatch_agent::worker::KIND, Arc::new(compaction))
        .register(hatch_goals::FEED_KIND, Arc::new(feed))
        .register(PROMPT_KIND, Arc::new(prompt_worker))
        .with_notice(Arc::new(move |job, text| {
            // Notices are rare (a job got disabled); a short-lived connection is fine.
            if let Ok(db) = hatch_store::Db::open(&home.join("hatch.db")) {
                let mut policy = notice_attention.clone();
                policy.tz = tz;
                let _ = Notifier::new(&db, policy).notify(
                    Priority::High,
                    text,
                    &format!(
                        "job-disabled:{}:{}",
                        job.id,
                        hatch_core::time::now().timestamp()
                    ),
                    &hatch_core::time::now(),
                );
            }
        }));
    Ok(RETIRED_KINDS.iter().fold(engine, |e, kind| e.register(kind, Arc::new(FnHandler(retired)))))
}

/// Default jobs created (disabled) by `hatch init`.
pub fn default_jobs() -> Vec<NewJob> {
    let mut brief = NewJob::new("daily-brief", brief::KIND, "daily 08:30");
    brief.catch_up = hatch_scheduler::CatchUp::Once;
    brief.done_condition = "当天的简报已生成（同一天只生成一次）".into();
    let mut flush = NewJob::new("memory-flush", memory_flush::KIND, "daily 03:15");
    flush.delivery = hatch_scheduler::Delivery::Silent;
    flush.done_condition = "整理报告已生成；只合并近乎相同的记录，其余只提议".into();
    let mut extract = NewJob::new("memory-extract", memory_extract::KIND, "daily 04:00");
    extract.delivery = hatch_scheduler::Delivery::Silent;
    extract.done_condition = "新会话内容已提炼为记忆；冲突只提议不自动写".into();
    let mut synthesis = NewJob::new("memory-synthesis", memory_synthesis::KIND, "daily 02:30");
    synthesis.delivery = hatch_scheduler::Delivery::Silent;
    synthesis.done_condition = "“当前理解”文档已更新；只读摘要，不写新记忆".into();
    let mut feed = NewJob::new("daily-feed", hatch_goals::FEED_KIND, "daily 07:30");
    feed.done_condition = "当天的动态已生成（同一天只生成一次），每条都标明来源事实".into();
    for j in [
        &mut brief,
        &mut flush,
        &mut extract,
        &mut synthesis,
        &mut feed,
    ] {
        j.enabled = false;
        j.owner = "system".into();
    }
    vec![brief, flush, extract, synthesis, feed]
}

/// Create the default jobs that do not exist yet. Returns the names created.
pub fn ensure_default_jobs(app: &App) -> Result<Vec<String>> {
    let store = JobStore::new(&app.db);
    let now = hatch_core::time::now();
    let mut created = Vec::new();
    for j in default_jobs() {
        if store.find(&j.name)?.is_none() {
            store.add(&j, &now, &app.tz)?;
            created.push(j.name.clone());
        }
    }
    Ok(created)
}

#[cfg(test)]
#[path = "../tests/unit/sched.rs"]
mod tests;
