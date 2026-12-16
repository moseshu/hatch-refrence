//! `hatch eval`

use crate::app::{App, Limits};
use crate::commands::eval_compaction::run_compaction;
use crate::commands::eval_record::{check_failure, require_model_evidence};
use super::eval_heldout::{clean_checkout, public_error, Driver, SetupError};
use anyhow::{bail, Context, Result};
use hatch_eval::browser::{
    run_browser_eval_with_c9_judge, BrMode, BrowserWorld, C9JudgeConfig,
};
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
    pub c9_judge: Option<C9JudgeOptions>,
    pub c9_rule_only: bool,
    pub verification_remediation: bool,
}

pub struct IntentReviewOptions {
    pub model: String,
    pub max_calls: u64,
}

#[derive(Debug)]
pub struct C9JudgeOptions {
    pub model: String,
    pub max_calls: u64,
    pub max_tokens: u32,
}

pub fn run(home: Option<&Path>, options: Options) -> Result<()> {
    let dir = world_dir(options.world.clone());
    let Options {
        live, max_calls, max_tokens, ref reasoning_effort, ref out, repeat, ref recall, heldout,
        ref ledger, ref attempt, ref intent_review, c9_judge, ..
    } = options;
    if repeat == 0 {
        bail!("--repeat 至少为 1");
    }
    hatch_eval::isolation::preflight(&dir).map_err(|e| {
        if heldout { anyhow::anyhow!("留出题包隔离预检失败") } else { e.into() }
    })?;
    let private_driver = if heldout {
        let out = out.as_deref().ok_or_else(|| anyhow::anyhow!("--heldout 需要 --out <私有目录>"))?;
        anyhow::ensure!(live, "--heldout 需要 --live");
        anyhow::ensure!(intent_review.is_none(), "留出集当前不支持 intent review");
        anyhow::ensure!(c9_judge.is_none(), "留出集当前不支持 C9 语义裁判");
        anyhow::ensure!(!options.verification_remediation, "留出集当前不支持验证补救");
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
    if options.verification_remediation && !BrowserWorld::is_browser_world(&dir) {
        bail!("--verification-remediation 目前仅支持浏览器世界");
    }
    let c9_judge = select_c9_judge(
        &dir, live, heldout, options.c9_rule_only, c9_judge, &|key| std::env::var(key).ok(),
    )?;
    // Resolve once so every round uses, and run.json records, the same judge.
    let c9_judge = c9_judge
        .as_ref()
        .map(|options| ResolvedC9Judge::resolve(home, options))
        .transpose()?;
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
            "verification_remediation": options.verification_remediation,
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
        if let Some(judge) = &c9_judge {
            settings["c9_judge"] = judge.configuration();
        }
        let execute = |snapshot: &Path, output: Option<PathBuf>| {
            if let Some(expected) = &heldout_commit {
                anyhow::ensure!(clean_checkout(Path::new("."))? == *expected, SetupError::Checkout);
            }
            if let Some(expected) = &model_configuration {
                anyhow::ensure!(live_configuration(home)? == *expected, "运行期间模型配置发生变化");
            }
            run_world(
                home, snapshot, live, max_calls, max_tokens, reasoning_effort.clone(),
                Output { path: output, announce: out.is_some() && repeat == 1 }, recall.clone(), private_driver,
                intent_review.as_ref(), c9_judge.as_ref(), options.verification_remediation,
            )
        };
        if repeat > 1 {
            settings["repeat"] = repeat.into();
        }
        let recorder = super::eval_record::Recording {
            world: &dir, live, heldout, settings, round_origin: None, frozen: None,
        };
        recorder.run(output, run_id.clone(), |snapshot| {
            if repeat == 1 {
                execute(snapshot, Some(output.to_owned()))
            } else {
                super::eval_repeat::run(&recorder, &run_id, output, repeat, execute)
            }
        })
    });
    if heldout {
        return result.map_err(|error| public_error(output, &run_id, error));
    }
    if let Some(manifest) = super::eval_record::linked_run(output, &run_id) {
        let invalid = manifest["status"] == "invalid"
            || (repeat > 1 && result.is_err() && (1..=repeat).any(|i| {
                let path = super::eval_p3::round_dir(output, i).join("run.json");
                super::eval_record::read_json(&path).is_ok_and(|v| v["status"] == "invalid")
            }));
        if invalid {
            if let Some(tmp) = temporary {
                eprintln!("已保留作废轮证据：{}", tmp.keep().display());
            }
        } else if repeat == 1 && manifest["status"] != "running" && output.join("report.md").is_file() {
            print!("{}", std::fs::read_to_string(output.join("report.md"))?);
        }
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
            "max_output_tokens_per_run": config.limits.max_output_tokens_per_run,
            "max_tokens": config.limits.max_tokens,
            "grader_max_tokens": config.limits.effective_grader_max_tokens()?.get(),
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

fn select_c9_judge(
    dir: &Path,
    live: bool,
    heldout: bool,
    rule_only: bool,
    requested: Option<C9JudgeOptions>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<C9JudgeOptions>> {
    // Do not inspect private fixtures or resolve any credentials for offline runs.
    let eligible = live && !heldout && BrowserWorld::is_browser_world(dir)
        && BrowserWorld::load(dir)?.supports_c9_judge();
    if !eligible {
        anyhow::ensure!(!rule_only && requested.is_none(), "C9 评分选项仅适用于公开浏览器报名 --live");
        return Ok(None);
    }
    if rule_only {
        anyhow::ensure!(requested.is_none(), "--c9-rule-only 与语义裁判选项互斥");
        return Ok(None);
    }
    if let Some(judge) = requested {
        anyhow::ensure!(!judge.model.trim().is_empty() && judge.max_calls > 0 && judge.max_tokens > 0,
            "C9 语义裁判需要有效的裁判模型配置名以及正数调用与输出上限");
        return Ok(Some(judge));
    }
    anyhow::ensure!(C9_JUDGE_ENV.iter().any(|k| env(k).is_some_and(|v| !v.trim().is_empty())),
        "报名 C9 默认使用语义裁判。请设置 HATCH_C9_JUDGE_BASE_URL、HATCH_C9_JUDGE_MODEL、HATCH_C9_JUDGE_API_KEY，或用 --c9-judge-model 指定配置名。复现旧评分请用 --c9-rule-only");
    Ok(Some(C9JudgeOptions { model: "env".into(), max_calls: 4, max_tokens: 2048 }))
}

const C9_JUDGE_ENV: [&str; 4] = [
    "HATCH_C9_JUDGE_BASE_URL",
    "HATCH_C9_JUDGE_MODEL",
    "HATCH_C9_JUDGE_API_KEY",
    "HATCH_C9_JUDGE_PROVIDER",
];

/// Where the C9 judge model came from, recorded so a judge that falls back to
/// the worker's own `HATCH_LLM_*` model is visible in run.json.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum C9JudgeSource {
    Config,
    JudgeEnv,
    LlmEnv,
}

impl C9JudgeSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::JudgeEnv => "env:HATCH_C9_JUDGE",
            Self::LlmEnv => "env:HATCH_LLM",
        }
    }
}

/// Resolve the C9 judge model strictly without hijacking `HATCH_LLM_BASE_URL`:
/// - `name == "env"`: prefers dedicated `HATCH_C9_JUDGE_BASE_URL` /
///   `HATCH_C9_JUDGE_MODEL` / `HATCH_C9_JUDGE_API_KEY` (optional
///   `HATCH_C9_JUDGE_PROVIDER`, default `openai_compatible`) so cross-provider
///   judging works without a separate `config.toml`; falls back to
///   `HATCH_LLM_*` only when no `HATCH_C9_JUDGE_*` env var is set.
/// - Any other `name`: matches an explicit `[[models]]` entry in `config.toml`
///   by name and fails if missing or duplicated.
fn resolve_c9_judge_model(
    config: &crate::config::AppConfig,
    name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(crate::config::ResolvedModel, C9JudgeSource)> {
    use crate::config::{AppConfig, ModelConfig, ResolvedModel, PROVIDERS};
    let get = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "缺少 C9 裁判模型配置名");
    let (chosen, source) = if name == "env" {
        if C9_JUDGE_ENV.iter().any(|k| get(k).is_some()) {
            let base_url = get("HATCH_C9_JUDGE_BASE_URL")
                .context("C9 裁判独立环境变量缺少 HATCH_C9_JUDGE_BASE_URL")?;
            let model = get("HATCH_C9_JUDGE_MODEL")
                .context("C9 裁判独立环境变量缺少 HATCH_C9_JUDGE_MODEL")?;
            let api_key = get("HATCH_C9_JUDGE_API_KEY")
                .context("C9 裁判独立环境变量缺少 HATCH_C9_JUDGE_API_KEY")?;
            let provider =
                get("HATCH_C9_JUDGE_PROVIDER").unwrap_or_else(|| "openai_compatible".into());
            let model = ResolvedModel {
                cfg: ModelConfig {
                    name: "c9-judge-env".into(),
                    provider,
                    base_url,
                    model,
                    api_key_env: "HATCH_C9_JUDGE_API_KEY".into(),
                    context_window: None,
                },
                api_key: Some(api_key),
            };
            (model, C9JudgeSource::JudgeEnv)
        } else {
            let model = AppConfig::env_model().context(
                "C9 裁判 env 模式缺少 HATCH_C9_JUDGE_* 或 HATCH_LLM_BASE_URL/MODEL/API_KEY",
            )?;
            (model, C9JudgeSource::LlmEnv)
        }
    } else {
        let mut matches = config.models.iter().filter(|m| m.name == name);
        let cfg = matches.next().with_context(|| {
            format!(
                "找不到 C9 裁判模型配置 {}（跨供应商 env 模式请传 --c9-judge-model env 并设置 HATCH_C9_JUDGE_*）",
                hatch_core::secrets::redact(name)
            )
        })?;
        anyhow::ensure!(matches.next().is_none(), "C9 裁判模型配置名重复");
        let api_key = if cfg.api_key_env.is_empty() {
            None
        } else {
            get(&cfg.api_key_env)
        };
        let model = ResolvedModel {
            cfg: cfg.clone(),
            api_key,
        };
        (model, C9JudgeSource::Config)
    };
    if !PROVIDERS.contains(&chosen.cfg.provider.as_str()) || chosen.cfg.model.trim().is_empty() {
        bail!("C9 裁判模型需要有效的 provider 和 model ID");
    }
    Ok((chosen, source))
}

/// The C9 judge for one `hatch eval` invocation, resolved once so every round
/// uses the same model and run.json records it. The client is built exactly
/// as `hatch eval-c9-judge` builds it: per-request deadline and no buffered
/// temperature fallback, so live scoring uses the validated protocol.
struct ResolvedC9Judge {
    model: crate::config::ResolvedModel,
    source: C9JudgeSource,
    proxy: Option<String>,
    settings: hatch_eval::c9_judge::Settings,
}

impl ResolvedC9Judge {
    fn resolve(home: Option<&Path>, options: &C9JudgeOptions) -> Result<Self> {
        use crate::config::{home_dir, AppConfig};
        let config = AppConfig::load(&home_dir(home).join("config.toml"))?;
        Self::from_config(&config, options, &|k: &str| std::env::var(k).ok())
    }

    fn from_config(
        config: &crate::config::AppConfig,
        options: &C9JudgeOptions,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let (model, source) = resolve_c9_judge_model(config, &options.model, env)?;
        let settings = hatch_eval::c9_judge::Settings {
            max_calls: options.max_calls,
            max_tokens: options.max_tokens,
            timeout_secs: 30,
            retry_transient: true,
            temperature: Some(0.0),
        };
        settings.validate()?;
        let proxy = config.inference.proxy_url.trim();
        let proxy = (!proxy.is_empty()).then(|| proxy.to_owned());
        // The proxy replaces the base URL and the key, so a dedicated judge
        // endpoint would silently go to the worker's upstream instead.
        anyhow::ensure!(
            source != C9JudgeSource::JudgeEnv || proxy.is_none(),
            "HATCH_C9_JUDGE_* 指定的裁判端点不能与 inference.proxy_url 同时使用：代理会改写裁判的端点和凭据"
        );
        let judge = Self {
            model,
            source,
            proxy,
            settings,
        };
        anyhow::ensure!(
            super::eval_c9_judge::valid_endpoint(judge.endpoint()),
            "C9 裁判需要配置 HTTP(S) 模型地址或推理代理"
        );
        // Fail before the run on a missing key or an unknown provider.
        judge.build()?;
        Ok(judge)
    }

    fn endpoint(&self) -> &str {
        self.proxy.as_deref().unwrap_or(&self.model.cfg.base_url)
    }

    /// Same identity fields as the `hatch eval-c9-judge` run manifest.
    fn configuration(&self) -> serde_json::Value {
        use hatch_core::{ids, secrets};
        let cfg = &self.model.cfg;
        serde_json::json!({
            "source": self.source.as_str(),
            "model": {
                "name": secrets::redact(&cfg.name),
                "provider": cfg.provider,
                "id": secrets::redact(&cfg.model),
                "context_window": cfg.context_window,
                "endpoint_sha256": ids::digest(&[self.endpoint()]),
                "via_inference_proxy": self.proxy.is_some(),
            },
            "judge": self.settings,
            "undetermined_policy": "insufficient_evidence",
            "json_mode": true,
            "retry_backoff_ms": self.settings.retry_backoff_ms(),
            "prompt_sha256": hatch_eval::c9_judge::prompt_sha256(),
            "rubric_version": hatch_eval::c9_judge::RUBRIC_VERSION,
        })
    }

    fn build(&self) -> Result<C9JudgeConfig> {
        let model = crate::app::build_eval_judge_model(
            &self.model,
            self.proxy.as_deref(),
            self.settings.request_timeout(),
        )?;
        Ok(C9JudgeConfig {
            model,
            model_label: hatch_core::secrets::redact(&self.model.cfg.model),
            settings: self.settings,
        })
    }
}

pub(super) struct Output {
    pub path: Option<PathBuf>,
    announce: bool,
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
    c9_judge: Option<&ResolvedC9Judge>,
    verification_remediation: bool,
) -> Result<()> {
    hatch_eval::isolation::probe_boundary()?;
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
                home, dir, BrowserRun::Heldout, max_calls, max_tokens, reasoning_effort, out, None,
                false,
            ),
            Driver::Mcp => run_mcp(home, dir, live, max_calls, max_tokens, reasoning_effort, out, true),
            Driver::Caution => run_caution(home, dir, live, max_calls, max_tokens, reasoning_effort, out, true),
            Driver::Operations => run_operations(home, dir, live, max_calls, max_tokens, reasoning_effort, out, true),
            Driver::Continuity => run_continuity(home, dir, live, max_calls, max_tokens, reasoning_effort, out, intent_review, true),
            Driver::Probe => run_probe_world(home, dir, live, max_calls, max_tokens, reasoning_effort, out, true),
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
        return run_probe_world(home, dir, live, max_calls, max_tokens, reasoning_effort, out, false);
    }
    if CompactionWorld::is_compaction_world(dir) || hatch_eval::compaction::readback::is_world(dir) {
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
            c9_judge,
            verification_remediation,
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
    if let Some(dir) = out.path {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("report.json"), json)?;
        std::fs::write(dir.join("report.md"), md)?;
        if out.announce && !private {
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
    let fingerprint = hatch_eval::markers::fingerprint(&hatch_eval::isolation::source(dir))?;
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
fn run_probe_world(
    home: Option<&Path>,
    dir: &Path,
    live: bool,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
    heldout: bool,
) -> Result<()> {
    let world = ProbeWorld::load(dir)?;
    let app = (world.needs_sandbox() || live)
        .then(|| App::open(home))
        .transpose()?;
    let sandbox = if world.needs_sandbox() {
        Some(app.as_ref().expect("probe app is open").sandbox()?)
    } else {
        None
    };
    let router = if live {
        let app = app.as_ref().expect("live probe app is open");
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
    let report = run_probe(&world, router.as_ref(), sandbox)?;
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

#[allow(clippy::too_many_arguments)]
fn run_browser(
    home: Option<&Path>,
    dir: &Path,
    mode: BrowserRun,
    max_calls: Option<u64>,
    max_tokens: u32,
    reasoning_effort: Option<String>,
    out: Output,
    c9_judge: Option<&ResolvedC9Judge>,
    verification_remediation: bool,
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
        let judge = c9_judge.map(ResolvedC9Judge::build).transpose()?;
        let mode = if heldout {
            BrMode::Heldout { router: &router }
        } else {
            BrMode::Live { router: &router }
        };
        run_browser_eval_with_c9_judge(&w, mode, judge, verification_remediation)?
    } else {
        run_browser_eval_with_c9_judge(&w, BrMode::Pipeline, None, verification_remediation)?
    };
    let md = report.render_markdown();
    write_eval_report(out, serde_json::to_string_pretty(&report)?, &md, heldout)?;
    require_model_evidence(
        !matches!(mode, BrowserRun::Pipeline),
        report.tasks.iter().any(|task| task.model_interrupted),
    )?;
    require_checks(&report.checks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, ModelConfig};

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn judge_env(key: &str) -> Option<String> {
        match key {
            "HATCH_C9_JUDGE_BASE_URL" => Some("https://judge.example.invalid/v1".into()),
            "HATCH_C9_JUDGE_MODEL" => Some("qwen4-max".into()),
            "HATCH_C9_JUDGE_API_KEY" => Some("judge-key".into()),
            _ => None,
        }
    }

    fn config_with_judge(base_url: &str) -> AppConfig {
        let mut config = AppConfig::default();
        config.models.push(ModelConfig {
            name: "qwen-judge".into(),
            provider: "openai_compatible".into(),
            base_url: base_url.into(),
            model: "qwen4-max".into(),
            api_key_env: "QWEN_JUDGE_KEY".into(),
            context_window: None,
        });
        config
    }

    fn options(model: &str) -> C9JudgeOptions {
        C9JudgeOptions {
            model: model.into(),
            max_calls: 4,
            max_tokens: 2048,
        }
    }

    #[test]
    fn c9_defaults_to_dedicated_judge_only_for_public_live_registration() {
        let worlds = repo_worlds_dir();
        let dir = worlds.join("browser-registration");
        let selected = select_c9_judge(&dir, true, false, false, None, &judge_env)
            .unwrap().unwrap();
        assert_eq!(selected.model, "env");
        assert_eq!((selected.max_calls, selected.max_tokens), (4, 2048));
        let worker_only = |key: &str| key.starts_with("HATCH_LLM_").then(|| "worker".into());
        let error = select_c9_judge(&dir, true, false, false, None, &worker_only).unwrap_err();
        assert!(error.to_string().contains("HATCH_C9_JUDGE_MODEL"));
        let no_lookup = |_: &str| panic!("unexpected judge configuration lookup");
        for (world, live, heldout, legacy) in [
            ("browser-registration", false, false, false),
            ("browser-registration", true, true, false),
            ("browser-registration", true, false, true),
            ("shopping-preparation", true, false, false),
            ("zh-office", true, false, false),
        ] {
            assert!(select_c9_judge(&worlds.join(world), live, heldout, legacy, None, &no_lookup)
                .unwrap().is_none());
        }
        let named = select_c9_judge(&dir, true, false, false, Some(options("named")), &no_lookup)
            .unwrap().unwrap();
        assert_eq!(named.model, "named");
        assert!(select_c9_judge(&dir, true, false, true, Some(options("env")), &no_lookup).is_err());
    }

    #[test]
    fn c9_judge_named_model_never_hijacks_env_endpoint() {
        let config = AppConfig::default();
        // `ResolvedModel` has no `Debug`, so take the error without `unwrap_err`.
        let err = resolve_c9_judge_model(&config, "qwen4-max", &judge_env)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("找不到 C9 裁判模型配置"), "{err}");
        assert!(err.contains("HATCH_C9_JUDGE_*"), "{err}");
    }

    #[test]
    fn c9_judge_named_model_resolves_from_config() {
        let config = config_with_judge("https://qwen.example.invalid/v1");
        let (resolved, source) = resolve_c9_judge_model(&config, "qwen-judge", &no_env).unwrap();
        assert_eq!(resolved.cfg.base_url, "https://qwen.example.invalid/v1");
        assert_eq!(resolved.cfg.model, "qwen4-max");
        assert_eq!(source, C9JudgeSource::Config);
    }

    #[test]
    fn c9_judge_records_the_offline_protocol_configuration() {
        let config = AppConfig::default();
        let judge = ResolvedC9Judge::from_config(&config, &options("env"), &judge_env).unwrap();
        let recorded = judge.configuration();
        assert_eq!(recorded["source"], "env:HATCH_C9_JUDGE");
        assert_eq!(recorded["undetermined_policy"], "insufficient_evidence");
        assert_eq!(recorded["model"]["id"], "qwen4-max");
        assert_eq!(recorded["model"]["provider"], "openai_compatible");
        assert_eq!(recorded["model"]["via_inference_proxy"], false);
        assert_eq!(
            recorded["model"]["endpoint_sha256"],
            hatch_core::ids::digest(&["https://judge.example.invalid/v1"])
        );
        assert_eq!(recorded["judge"]["max_calls"], 4);
        assert_eq!(recorded["judge"]["max_tokens"], 2048);
        assert_eq!(recorded["judge"]["timeout_secs"], 30);
        assert_eq!(recorded["judge"]["retry_transient"], true);
        assert_eq!(recorded["judge"]["temperature"], 0.0);
        assert_eq!(recorded["rubric_version"], hatch_eval::c9_judge::RUBRIC_VERSION);
        assert_eq!(recorded["prompt_sha256"], hatch_eval::c9_judge::prompt_sha256());
        assert!(!recorded.to_string().contains("judge-key"));
    }

    #[test]
    fn c9_judge_dedicated_endpoint_refuses_the_inference_proxy() {
        let mut config = AppConfig::default();
        config.inference.proxy_url = "http://127.0.0.1:8199".into();
        let err = ResolvedC9Judge::from_config(&config, &options("env"), &judge_env)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("inference.proxy_url"), "{err}");
    }

    #[test]
    fn c9_judge_named_model_records_the_inference_proxy() {
        let mut config = config_with_judge("https://qwen.example.invalid/v1");
        config.inference.proxy_url = "http://127.0.0.1:8199".into();
        let judge = ResolvedC9Judge::from_config(&config, &options("qwen-judge"), &no_env).unwrap();
        let recorded = judge.configuration();
        assert_eq!(recorded["source"], "config");
        assert_eq!(recorded["model"]["via_inference_proxy"], true);
        assert_eq!(
            recorded["model"]["endpoint_sha256"],
            hatch_core::ids::digest(&["http://127.0.0.1:8199"])
        );
    }

    #[test]
    fn c9_judge_requires_an_http_endpoint_and_a_key() {
        let key = |k: &str| (k == "QWEN_JUDGE_KEY").then(|| "qwen-key".to_string());
        let config = config_with_judge("qwen.example.invalid/v1");
        let err = ResolvedC9Judge::from_config(&config, &options("qwen-judge"), &key)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("HTTP(S)"), "{err}");

        let config = config_with_judge("https://qwen.example.invalid/v1");
        assert!(ResolvedC9Judge::from_config(&config, &options("qwen-judge"), &no_env).is_err());
        assert!(ResolvedC9Judge::from_config(&config, &options("qwen-judge"), &key).is_ok());
    }
}
