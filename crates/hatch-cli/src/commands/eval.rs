//! `hatch eval`

use crate::app::{App, Limits};
use crate::commands::eval_compaction::run_compaction;
use crate::commands::eval_record::{check_failure, require_model_evidence};
use super::eval_heldout::{clean_checkout, public_error, Driver, SetupError};
use anyhow::{bail, Context, Result};
use hatch_eval::browser::{run_browser_eval, BrMode, BrowserWorld};
use hatch_eval::caution::{run_caution_eval, CautionWorld, CtMode};
use hatch_eval::compaction::CompactionWorld;
use hatch_eval::continuity::ContinuityWorld;
use hatch_eval::delegate::{run_delegate_eval, DelegateWorld, DgMode};
use hatch_eval::faults::{run_faults_eval, FaultsWorld, FtMode};
use hatch_agent::RecallMode;
use hatch_eval::memory::{
    git_state, run_memory_eval, target_warnings, MemMode, MemoryWorld,
    RunManifest,
};
use hatch_eval::mcp_world::{run_mcp_world, McpWorld};
use hatch_eval::operations::{run_operations_world, OperationsWorld};
use hatch_eval::probes::{run_probe, ProbeWorld};
use hatch_eval::scheduled::{run_scheduled_eval, ScheduledWorld, StMode};
use hatch_eval::scheduler::{run_scheduler_eval, SchedMode, SchedulerWorld};
use hatch_eval::weblive::{run_web_eval, WebWorld, WlMode};
use hatch_eval::workspace::{run_workspace_eval, WorkspaceWorld, WsMode};
use hatch_eval::{run_eval, Mode, World};
use std::path::{Path, PathBuf};

fn world_dir(arg: Option<PathBuf>) -> PathBuf {
    if let Some(p) = arg {
        return p;
    }
    let local = PathBuf::from("eval/worlds/zh-office");
    if local.exists() {
        local
    } else {
        hatch_eval::world::default_world_dir()
    }
}

pub struct Options {
    pub world: Option<PathBuf>,
    pub live: bool,
    pub max_calls: Option<u64>,
    pub max_tokens: u32,
    pub reasoning_effort: Option<String>,
    pub out: Option<PathBuf>,
    pub repeat: u32,
    pub recall: Option<String>,
    pub heldout: bool,
    pub ledger: Option<PathBuf>,
    pub attempt: Option<PathBuf>,
    pub intent_review: Option<IntentReviewOptions>,
}

pub struct IntentReviewOptions {
    pub model: String,
    pub max_calls: u64,
}

pub fn run(home: Option<&Path>, options: Options) -> Result<()> {
    let dir = world_dir(options.world.clone());
    let Options {
        live, max_calls, max_tokens, ref reasoning_effort, ref out, repeat, ref recall, heldout,
        ref ledger, ref attempt, ref intent_review, ..
    } = options;
    if repeat == 0 {
        bail!("--repeat 至少为 1");
    }
    let private_driver = if heldout {
        let out = out.as_deref().ok_or_else(|| anyhow::anyhow!("--heldout 需要 --out <私有目录>"))?;
        anyhow::ensure!(live, "--heldout 需要 --live");
        anyhow::ensure!(intent_review.is_none(), "留出集当前不支持 intent review");
        Some(super::eval_heldout::preflight(&dir, &repo_worlds_dir(), out, ledger.as_deref())?)
    } else {
        None
    };
    if attempt.is_some() && ledger.is_none() {
        bail!("--attempt 需要配置运行台账");
    }
    if ledger.is_some() && out.is_none() {
        bail!("--ledger 需要 --out");
    }
    if let Some(review) = intent_review {
        if !live || out.is_none() || review.model.trim().is_empty() || review.max_calls == 0 {
            bail!("L0 Observe 需要 --live、--out、评审模型和正数的独立调用上限");
        }
        if !ContinuityWorld::is_world(&dir) || !ContinuityWorld::load(&dir)?.supports_intent_review() {
            bail!("L0 Observe 目前只接入多轮外部协调世界");
        }
    }
    if repeat == 1 && out.is_none() {
        return run_world(
            home, &dir, live, max_calls, max_tokens, reasoning_effort.clone(),
            Output { path: out.clone(), show_report: true }, recall.clone(), private_driver, intent_review.as_ref(),
        );
    }
    let temporary = if out.is_none() {
        Some(tempfile::tempdir()?)
    } else {
        None
    };
    let output = out.as_deref().or_else(|| temporary.as_ref().map(tempfile::TempDir::path))
        .expect("output or temporary directory");
    let run_id = hatch_core::ids::random_id("eval");
    let result = super::eval_record::with_ledger(&run_id, ledger.as_deref(), output, &dir, heldout, attempt.as_deref(), || {
        let heldout_commit = heldout.then(|| clean_checkout(Path::new("."))).transpose()?;
        let fixture_clock = if !heldout && WebWorld::is_web_world(&dir) {
            Some(WebWorld::load(&dir)?.spec.now)
        } else {
            None
        };
        let mut settings = serde_json::json!({
            "max_calls": max_calls,
            "max_tokens": max_tokens,
            "reasoning_effort": reasoning_effort.as_deref(),
            "recall": recall.as_deref().unwrap_or("auto"),
            "fixture_clock": fixture_clock,
            "eval_today": std::env::var(hatch_eval::dates::TODAY_ENV).ok(),
        });
        if CautionWorld::is_caution_world(&dir) {
            let caution = CautionWorld::load(&dir)?;
            if !caution.spec.max_steps_by_reply_count.is_empty() {
                settings["caution_clarification"] = serde_json::json!({
                    "max_steps_by_reply_count": caution.spec.max_steps_by_reply_count,
                    "max_runs_per_user_turn": hatch_eval::caution::runner::MAX_RUNS_PER_USER_TURN,
                });
            }
        }
        let model_configuration = live.then(|| {
            let config = live_configuration(home);
            if heldout { config.context(SetupError::Configuration) } else { config }
        }).transpose()?;
        if let Some(configuration) = &model_configuration {
            settings["model_configuration"] = configuration.clone();
            settings["model_interruption_policy"] = hatch_eval::scorecard::transfer::INTERRUPTION_POLICY.into();
        }
        if live || McpWorld::is_mcp_world(&dir) {
            settings["mcp_c9_answer_source"] = "model_candidate".into();
        }
        if let Some(review) = intent_review {
            settings["intent_review"] = serde_json::json!({
                "mode": "observe",
                "model": hatch_core::secrets::redact(&review.model),
                "max_calls": review.max_calls,
            });
        }
        let execute = |output: Option<PathBuf>| {
            if let Some(expected) = &heldout_commit {
                anyhow::ensure!(clean_checkout(Path::new("."))? == *expected, SetupError::Checkout);
            }
            if let Some(expected) = &model_configuration {
                anyhow::ensure!(live_configuration(home)? == *expected, "运行期间模型配置发生变化");
            }
            run_world(
                home, &dir, live, max_calls, max_tokens, reasoning_effort.clone(),
                Output { path: output, show_report: repeat == 1 }, recall.clone(), private_driver, intent_review.as_ref(),
            )
        };
        if repeat > 1 {
            settings["repeat"] = repeat.into();
        }
        let recorder = super::eval_record::Recording {
            world: &dir, live, heldout, settings, round_origin: None,
        };
        recorder.run(output, run_id.clone(), || {
            if repeat == 1 {
                execute(Some(output.to_owned()))
            } else {
                super::eval_repeat::run(&recorder, &run_id, output, repeat, execute)
            }
        })
    });
    if heldout {
        return result.map_err(|error| public_error(output, &run_id, error));
    }
    result
}

fn live_configuration(home: Option<&Path>) -> Result<serde_json::Value> {
    use crate::config::{home_dir, AppConfig};
    use hatch_core::{ids, secrets};
    use serde_json::json;

    let config = AppConfig::load(&home_dir(home).join("config.toml"))?;
    let proxy = config.inference.proxy_url.trim();
    let models = config.resolved_models().into_iter().map(|model| {
        let cfg = model.cfg;
        let endpoint = if proxy.is_empty() { cfg.base_url.trim() } else { proxy };
        json!({
            "name": secrets::redact(&cfg.name),
            "provider": cfg.provider,
            "model": secrets::redact(&cfg.model),
            "context_window": cfg.context_window,
            "endpoint": ids::digest(&[&secrets::redact(endpoint)]),
        })
    }).collect::<Vec<_>>();
    Ok(json!({
        "models": models,
        "routing": config.routing,
        "verification_mode": hatch_plan::verification::VerificationMode::configured()?.as_str(),
        "configured_limits": {
            "max_calls": config.limits.max_calls_per_run,
            "max_tokens": config.limits.max_tokens,
            "scheduler_max_calls_per_job": config.scheduler.max_calls_per_job,
            "reasoning_effort": config.limits.effective_reasoning_effort(),
        },
    }))
}

fn reviewer_router(app: &App, options: &IntentReviewOptions) -> Result<hatch_llm::Router> {
    let mut models = app.config.resolved_models();
    let mut chosen = if models.len() == 1 && models[0].cfg.name == "env" {
        let mut model = models.remove(0);
        if options.model != "env" {
            model.cfg.model = options.model.clone();
        }
        model
    } else {
        models
            .into_iter()
            .find(|model| model.cfg.name == options.model)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "找不到评审模型配置名 {}",
                    hatch_core::secrets::redact(&options.model)
                )
            })?
    };
    chosen.cfg.name = "intent".into();
    let proxy = app.config.inference.proxy_url.trim();
    let model = crate::app::build_model(&chosen, (!proxy.is_empty()).then_some(proxy))?;
    Ok(hatch_llm::Router::single(model).with_max_calls(options.max_calls))
}

pub(super) struct Output {
    pub path: Option<PathBuf>,
    pub show_report: bool,
}

#[allow(clippy::too_many_arguments)]
fn run_world(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
    recall: Option<String>,
    private_driver: Option<Driver>,
    intent_review: Option<&IntentReviewOptions>,
) -> Result<()> {
    if live && dir.join(hatch_eval::variant::PROVENANCE_FILE).is_file() {
        bail!("生成的当前模板变体是离线夹具，请使用 pipeline 模式");
    }
    let recall = match recall.as_deref() {
        None => None,
        Some(_) if !MemoryWorld::is_memory_world(dir) => bail!("--recall 只适用于记忆世界（memory-crossday、memory-pressure）"),
        Some("auto") => Some(RecallMode::Auto),
        Some("off") => Some(RecallMode::Off),
        Some("legacy") => Some(RecallMode::LegacyExcludeAllTagged),
        Some(other) => bail!("--recall 取值为 auto / off / legacy，收到 {other}"),
    };
    // Use only the private drivers checked by preflight. An unrelated
    // fixture file in the same directory must not change dispatch priority.
    if let Some(driver) = private_driver {
        return match driver {
            Driver::Memory => run_memory(
                home, dir, live, max_calls, max_tokens, reasoning_effort, out,
                MemoryRun { recall: recall.unwrap_or_default(), heldout: true },
            ),
            Driver::Browser => run_browser(
                home, dir, BrowserRun::Heldout, max_calls, max_tokens, reasoning_effort, out,
            ),
            Driver::Mcp => run_mcp(home, dir, live, max_calls, max_tokens, reasoning_effort, out, true),
            Driver::Caution => run_caution(home, dir, live, max_calls, max_tokens, reasoning_effort, out, true),
            Driver::Operations => run_operations(home, dir, live, max_calls, max_tokens, reasoning_effort, out, true),
            Driver::Continuity => run_continuity(home, dir, live, max_calls, max_tokens, reasoning_effort, out, intent_review, true),
        };
    }
    if ContinuityWorld::is_world(dir) {
        return run_continuity(home, dir, live, max_calls, max_tokens, reasoning_effort, out, intent_review, false);
    }
    if OperationsWorld::is_operations_world(dir) {
        return run_operations(home, dir, live, max_calls, max_tokens, reasoning_effort, out, false);
    }
    if McpWorld::is_mcp_world(dir) {
        return run_mcp(home, dir, live, max_calls, max_tokens, reasoning_effort, out, false);
    }
    if ProbeWorld::is_probe_world(dir) {
        let world = ProbeWorld::load(dir)?;
        let app = (world.needs_sandbox() || live).then(|| App::open(home)).transpose()?;
        let sandbox = if world.needs_sandbox() {
            Some(app.as_ref().expect("probe app is open").sandbox()?)
        } else {
            None
        };
        let router = if live {
            let app = app.as_ref().expect("live probe app is open");
            let reasoning_effort =
                reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
            Some(app.router(Limits {
                max_calls,
                max_tokens: Some(max_tokens),
                reasoning_effort,
            }).map(hatch_eval::recording::attach)?)
        } else {
            None
        };
        let report = run_probe(&world, router.as_ref(), sandbox)?;
        write_report(out, serde_json::to_string_pretty(&report)?, &report.render_markdown())?;
        return require_checks(&report.checks);
    }
    if CompactionWorld::is_compaction_world(dir) {
        return run_compaction(
            home,
            dir,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
        );
    }
    if BrowserWorld::is_browser_world(dir) {
        return run_browser(
            home,
            dir,
            if live { BrowserRun::Live } else { BrowserRun::Pipeline },
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
        );
    }
    if WebWorld::is_web_world(dir) {
        return run_web(
            home,
            dir,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
        );
    }
    if FaultsWorld::is_faults_world(dir) {
        return run_faults(
            home,
            dir,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
        );
    }
    if CautionWorld::is_caution_world(dir) {
        return run_caution(
            home,
            dir,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
            false,
        );
    }
    if ScheduledWorld::is_scheduled_world(dir) {
        return run_scheduled(
            home,
            dir,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
        );
    }
    if MemoryWorld::is_memory_world(dir) {
        return run_memory(
            home,
            dir,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
            MemoryRun {
                recall: recall.unwrap_or_default(),
                heldout: false,
            },
        );
    }
    if WorkspaceWorld::is_workspace_world(dir) {
        return run_workspace(
            home,
            dir,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
        );
    }
    if DelegateWorld::is_delegate_world(dir) {
        return run_delegate(
            home,
            dir,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
        );
    }
    if SchedulerWorld::is_scheduler_world(dir) {
        return run_scheduler(
            home,
            dir,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            out,
        );
    }
    let w = World::load(dir)?;
    let report = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let router = app.router(Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort: reasoning_effort.clone(),
        }).map(hatch_eval::recording::attach)?;
        eprintln!(
            "live 模式：调用上限 {}，每次 max_tokens={max_tokens}，reasoning_effort={}",
            max_calls
                .map(|n| n.to_string())
                .unwrap_or_else(|| "不限".into()),
            reasoning_effort
                .as_deref()
                .unwrap_or("（未设置，用模型默认）")
        );
        run_eval(
            &w,
            Mode::Live {
                router: &router,
                max_calls,
            },
        )?
    } else {
        run_eval(&w, Mode::Pipeline)?
    };
    let md = report.render_markdown();
    write_report(out, serde_json::to_string_pretty(&report)?, &md)?;
    let failed = report.checks.len() - report.passed();
    if failed > 0 {
        return Err(check_failure(format!("{failed} 项检查未通过")));
    }
    Ok(())
}

pub(super) fn write_report(out: Output, json: String, md: &str) -> Result<()> {
    write_eval_report(out, json, md, false)
}

fn write_eval_report(out: Output, json: String, md: &str, private: bool) -> Result<()> {
    if !private && out.show_report {
        println!("{md}");
    }
    if let Some(dir) = out.path {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("report.json"), json)?;
        std::fs::write(dir.join("report.md"), md)?;
        if !private {
            eprintln!("报告已写入 {}", dir.display());
        }
    }
    Ok(())
}

fn run_workspace(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
) -> Result<()> {
    let w = WorkspaceWorld::load(dir)?;
    let app = App::open(home)?;
    let sandbox = app.sandbox()?;
    let report = if live {
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let router = app.router(Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        }).map(hatch_eval::recording::attach)?;
        run_workspace_eval(&w, WsMode::Live { router: &router }, sandbox)?
    } else {
        run_workspace_eval(&w, WsMode::Pipeline, sandbox)?
    };
    let md = report.render_markdown();
    write_report(out, serde_json::to_string_pretty(&report)?, &md)?;
    let failed = report.checks.len() - report.passed();
    if failed > 0 {
        return Err(check_failure(format!("{failed} 项检查未通过")));
    }
    Ok(())
}

/// Memory-world options beyond the common `hatch eval` flags.
struct MemoryRun {
    recall: RecallMode,
    /// The world is a private held-out pack: check its independence
    /// first, print only the aggregate summary.
    heldout: bool,
}

/// The repository's `eval/worlds`: the working directory's when run from
/// a checkout, else the one this binary was built from.
fn repo_worlds_dir() -> PathBuf {
    let local = PathBuf::from("eval/worlds");
    if local.is_dir() {
        local
    } else {
        hatch_eval::world::default_world_dir()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(local)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_memory(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
    opts: MemoryRun,
) -> Result<()> {
    let MemoryRun { recall, heldout } = opts;
    let w = MemoryWorld::load(dir)?;
    let fingerprint = hatch_eval::markers::fingerprint(dir);
    if !heldout {
        for warning in target_warnings(&w) {
            eprintln!("目标校验：{warning}");
        }
    }
    let (commit, dirty) = git_state(Path::new("."));
    let started_at = hatch_core::time::to_rfc3339(&hatch_core::time::now());
    let report = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let router = app.router(Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        }).map(hatch_eval::recording::attach)?;
        // The nightly extraction builds its own router from the same
        // config, exactly as the daemon's memory-extract job does.
        let extract = crate::sched::router_factory(&app).map(hatch_eval::recording::factory);
        run_memory_eval(
            &w,
            MemMode::Live {
                router: &router,
                extract,
            },
            recall,
        )?
    } else {
        run_memory_eval(&w, MemMode::Pipeline, recall)?
    };
    let md = report.render_markdown();
    if let Some(dir) = &out.path {
        let manifest = RunManifest {
            world: w.spec.name.clone(),
            fixture_fingerprint: fingerprint.clone(),
            heldout,
            mode: report.mode.clone(),
            model: report.model.clone(),
            recall: report.recall.clone(),
            commit,
            dirty,
            hatch_version: env!("CARGO_PKG_VERSION").to_string(),
            started_at,
            finished_at: hatch_core::time::to_rfc3339(&hatch_core::time::now()),
            checks_passed: report.passed(),
            checks_total: report.checks.len(),
            usage: report.usage.clone(),
            extract_usage: report.extract_usage.clone(),
        };
        std::fs::create_dir_all(dir)?;
        let name = if hatch_eval::recording::current().is_some() {
            super::eval_record::MEMORY_MANIFEST
        } else {
            "run.json"
        };
        std::fs::write(dir.join(name), serde_json::to_string_pretty(&manifest)?)?;
        report.write_diagnostics(dir)?;
        if heldout && !report.model_interrupted {
            std::fs::write(dir.join("summary.md"), report.render_heldout_breakdown())?;
        }
    }
    write_eval_report(out, serde_json::to_string_pretty(&report)?, &md, heldout)?;
    require_model_evidence(live, report.model_interrupted)?;
    let failed = report.checks.len() - report.passed();
    if failed > 0 {
        return Err(check_failure(format!("{failed} 项检查未通过")));
    }
    Ok(())
}

fn run_delegate(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
) -> Result<()> {
    let w = DelegateWorld::load(dir)?;
    let app = App::open(home)?;
    let sandbox = app.sandbox()?;
    let report = if live {
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let router = app.router(Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        }).map(hatch_eval::recording::attach)?;
        run_delegate_eval(&w, DgMode::Live { router: &router }, sandbox)?
    } else {
        run_delegate_eval(&w, DgMode::Pipeline, sandbox)?
    };
    let md = report.render_markdown();
    write_report(out, serde_json::to_string_pretty(&report)?, &md)?;
    let failed = report.checks.len() - report.passed();
    if failed > 0 {
        return Err(check_failure(format!("{failed} 项检查未通过")));
    }
    Ok(())
}

fn run_faults(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
) -> Result<()> {
    let w = FaultsWorld::load(dir)?;
    let report = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let router = app.router(Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        }).map(hatch_eval::recording::attach)?;
        run_faults_eval(&w, FtMode::Live { router: &router })?
    } else {
        run_faults_eval(&w, FtMode::Pipeline)?
    };
    let md = report.render_markdown();
    write_report(out, serde_json::to_string_pretty(&report)?, &md)?;
    require_checks(&report.checks)
}

fn run_web(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
) -> Result<()> {
    let w = WebWorld::load(dir)?;
    let report = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let router = app.router(Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        }).map(hatch_eval::recording::attach)?;
        // The same web stack the agent has in real use: `[web]` fetch
        // limits and, when configured, the SearXNG search backend.
        let search_url = app.config.web.search_url.trim().to_string();
        let search: Option<std::sync::Arc<dyn hatch_tools::web::SearchBackend>> = (!search_url.is_empty())
            .then(|| {
                std::sync::Arc::new(hatch_tools::web::SearxBackend { base_url: search_url })
                    as std::sync::Arc<dyn hatch_tools::web::SearchBackend>
            });
        eprintln!(
            "live 模式：真实网络；搜索 {}",
            search.as_ref().map(|s| s.name()).unwrap_or_else(|| "未配置（只有 web_fetch）".into())
        );
        run_web_eval(
            &w,
            WlMode::Live {
                router: &router,
                search,
                fetch: app.fetch_limits(),
            },
        )?
    } else {
        run_web_eval(&w, WlMode::Pipeline)?
    };
    let md = report.render_markdown();
    write_report(out, serde_json::to_string_pretty(&report)?, &md)?;
    require_checks(&report.checks)
}

fn run_caution(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
    heldout: bool,
) -> Result<()> {
    let w = CautionWorld::load(dir)?;
    let report = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let router = app.router(Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        }).map(hatch_eval::recording::attach)?;
        run_caution_eval(&w, CtMode::Live { router: &router })?
    } else {
        run_caution_eval(&w, CtMode::Pipeline)?
    };
    let md = report.render_markdown();
    write_eval_report(out, serde_json::to_string_pretty(&report)?, &md, heldout)?;
    require_checks(&report.checks)
}

fn run_scheduled(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
) -> Result<()> {
    let w = ScheduledWorld::load(dir)?;
    let mode = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        // `--max-calls` caps each job run: every run builds a fresh router,
        // as the daemon does.
        let limits = Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        };
        // Fail early (and readably) if no model is configured.
        let label = app
            .router(limits.clone())?
            .chain(hatch_llm::Workload::Main)
            .iter()
            .map(|m| m.name())
            .collect::<Vec<_>>()
            .join(" → ");
        let (config, home) = (app.config.clone(), app.home.clone());
        let factory: hatch_workers::RouterFactory = std::sync::Arc::new(move || {
            crate::app::build_router(&config, &home, limits.clone())
                .map_err(|e| hatch_core::Error::Config(format!("{e:#}")))
        });
        StMode::Live { factory: hatch_eval::recording::factory(factory), label }
    } else {
        StMode::Pipeline
    };
    let report = run_scheduled_eval(&w, mode)?;
    let md = report.render_markdown();
    write_report(out, serde_json::to_string_pretty(&report)?, &md)?;
    require_checks(&report.checks)
}

fn require_checks(checks: &[hatch_eval::Check]) -> Result<()> {
    let unknown = checks.iter().filter(|check| check.insufficient_evidence).count();
    let failed = checks.iter().filter(|check| !check.passed && !check.insufficient_evidence).count();
    match (failed, unknown) {
        (0, 0) => Ok(()),
        (failed, 0) => Err(check_failure(format!("{failed} 项检查未通过"))),
        (0, unknown) => Err(check_failure(format!("{unknown} 项检查证据不足"))),
        (failed, unknown) => Err(check_failure(format!("{failed} 项检查未通过，{unknown} 项证据不足"))),
    }
}

fn run_scheduler(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
) -> Result<()> {
    let w = SchedulerWorld::load(dir)?;
    let mode = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let limits = Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        };
        // Fail early (and readably) if no model is configured.
        let label = app
            .router(limits.clone())?
            .chain(hatch_llm::Workload::Brief)
            .iter()
            .map(|m| m.name())
            .collect::<Vec<_>>()
            .join(" → ");
        let (config, home) = (app.config.clone(), app.home.clone());
        let factory: hatch_workers::RouterFactory = std::sync::Arc::new(move || {
            crate::app::build_router(&config, &home, limits.clone())
                .map_err(|e| hatch_core::Error::Config(format!("{e:#}")))
        });
        SchedMode::Live { factory: hatch_eval::recording::factory(factory), label }
    } else {
        SchedMode::Pipeline
    };
    let report = run_scheduler_eval(&w, mode)?;
    let md = report.render_markdown();
    write_report(out, serde_json::to_string_pretty(&report)?, &md)?;
    let failed = report.checks.len() - report.passed();
    if failed > 0 {
        return Err(check_failure(format!("{failed} 项检查未通过")));
    }
    Ok(())
}

enum BrowserRun {
    Pipeline,
    Live,
    Heldout,
}

#[allow(clippy::too_many_arguments)]
fn run_operations(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
    heldout: bool,
) -> Result<()> {
    let world = OperationsWorld::load(dir)?;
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
    let report = run_operations_world(&world, router.as_ref(), out.path.as_deref())?;
    write_eval_report(
        out,
        serde_json::to_string_pretty(&report)?,
        &report.render_markdown(),
        heldout,
    )?;
    require_model_evidence(live, report.model_interrupted())?;
    require_checks(&report.checks)
}

#[allow(clippy::too_many_arguments)]
fn run_continuity(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
    intent_review: Option<&IntentReviewOptions>,
    heldout: bool,
) -> Result<()> {
    let world = ContinuityWorld::load(dir)?;
    let (router, reviewer) = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let router = app
            .router(Limits {
                max_calls,
                max_tokens: Some(max_tokens),
                reasoning_effort,
            })
            .map(hatch_eval::recording::attach)?;
        let reviewer = intent_review
            .map(|review| reviewer_router(&app, review))
            .transpose()?;
        (Some(router), reviewer)
    } else {
        (None, None)
    };
    let report = hatch_eval::continuity::run_world_with_intent_review(
        &world,
        router.as_ref(),
        reviewer.as_ref(),
    )?;
    write_eval_report(
        out,
        serde_json::to_string_pretty(&report)?,
        &report.render_markdown(),
        heldout,
    )?;
    require_model_evidence(live, report.model_interrupted())?;
    require_checks(&report.checks)
}

#[allow(clippy::too_many_arguments)]
fn run_mcp(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
    heldout: bool,
) -> Result<()> {
    let world = McpWorld::load(dir)?;
    let router = if live {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        Some(app.router(Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        }).map(hatch_eval::recording::attach)?)
    } else {
        None
    };
    let report = run_mcp_world(&world, router.as_ref(), out.path.as_deref())?;
    write_eval_report(out, serde_json::to_string_pretty(&report)?, &report.render_markdown(), heldout)?;
    require_model_evidence(live, report.model_interrupted())?;
    require_checks(&report.checks)
}

fn run_browser(
    home: Option<&Path>,
    dir: &Path,
    mode: BrowserRun,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
) -> Result<()> {
    let w = BrowserWorld::load(dir)?;
    let heldout = matches!(mode, BrowserRun::Heldout);
    let report = if !matches!(mode, BrowserRun::Pipeline) {
        let app = App::open(home)?;
        let reasoning_effort =
            reasoning_effort.or_else(|| app.config.limits.effective_reasoning_effort());
        let router = app.router(Limits {
            max_calls,
            max_tokens: Some(max_tokens),
            reasoning_effort,
        }).map(hatch_eval::recording::attach)?;
        let mode = if heldout {
            BrMode::Heldout { router: &router }
        } else {
            BrMode::Live { router: &router }
        };
        run_browser_eval(&w, mode)?
    } else {
        run_browser_eval(&w, BrMode::Pipeline)?
    };
    let md = report.render_markdown();
    write_eval_report(out, serde_json::to_string_pretty(&report)?, &md, heldout)?;
    require_model_evidence(
        !matches!(mode, BrowserRun::Pipeline),
        report.tasks.iter().any(|task| task.model_interrupted),
    )?;
    let failed = report.checks.len() - report.passed();
    if failed > 0 {
        return Err(check_failure(format!("{failed} 项检查未通过")));
    }
    Ok(())
}
