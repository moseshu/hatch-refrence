//! C9 P2 judge-only entry point. Browser evaluations keep their own scoring path.

use crate::config::{home_dir, AppConfig, ResolvedModel};
use anyhow::{bail, ensure, Context, Result};
use hatch_core::{ids, secrets, time, CancelToken};
use hatch_eval::c9_judge::{self, Case, Failure, Judge, Observation, Outcome, Settings};
use hatch_llm::UsageTotals;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

const RUN_FILE: &str = "judge-run.json";
const REPORT_FILE: &str = "judge-report.jsonl";

#[derive(clap::Args)]
pub struct Options {
    /// 独立裁判的配置名。只有显式指定 env 时才使用环境模型。
    #[arg(long)]
    model: String,
    /// 裁判总请求上限，含重试。
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    max_calls: u64,
    /// 裁判每次请求的输出 token 上限。
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    max_tokens: u32,
    /// 每次请求的超时秒数。
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    timeout_secs: u32,
    /// 在剩余预算内允许瞬时供应商错误或超时重试一次。
    #[arg(long)]
    retry_transient: bool,
    /// 裁判模型支持采样温度时固定为 0。
    #[arg(long)]
    temperature_zero: bool,
    /// C9 审批点快照 JSONL。
    #[arg(long)]
    input: PathBuf,
    /// 私有输出目录，须为空。
    #[arg(long)]
    out: PathBuf,
    /// 实际请求裁判模型（会产生费用）。默认只做本地预检。
    #[arg(long)]
    live: bool,
}

#[derive(Serialize)]
struct CaseReport<'a> {
    id: &'a str,
    judge_usage: &'a Value,
    #[serde(flatten)]
    observation: Observation,
}

#[derive(Default)]
struct Progress {
    judged: usize,
    undetermined: usize,
    workflow_controls: usize,
    timed_out_attempts: usize,
}

impl Progress {
    fn record(&mut self, observation: &Observation) {
        match &observation.outcome {
            Outcome::Judged { .. } => self.judged += 1,
            Outcome::Undetermined { .. } => self.undetermined += 1,
            Outcome::WorkflowControl => self.workflow_controls += 1,
        }
        self.timed_out_attempts += observation
            .attempt_failures
            .iter()
            .filter(|failure| **failure == Failure::Timeout)
            .count();
    }

    fn outcomes(&self, input_cases: usize) -> Value {
        json!({
            "judged": self.judged,
            "undetermined": self.undetermined,
            "workflow_controls": self.workflow_controls,
            "unprocessed": input_cases - self.judged - self.undetermined - self.workflow_controls,
        })
    }
}

pub fn run(home: Option<&Path>, options: Options) -> Result<()> {
    let settings = Settings {
        max_calls: options.max_calls,
        max_tokens: options.max_tokens,
        timeout_secs: options.timeout_secs,
        retry_transient: options.retry_transient,
        temperature: options.temperature_zero.then_some(0.0),
    };
    settings.validate()?;
    let config = AppConfig::load(&home_dir(home).join("config.toml"))?;
    let chosen = resolve_model(&config, &options.model)?;
    let proxy = config.inference.proxy_url.trim();
    let proxy = (!proxy.is_empty()).then_some(proxy);
    let endpoint = proxy.unwrap_or(&chosen.cfg.base_url);
    ensure!(
        valid_endpoint(endpoint),
        "C9 裁判需要配置 HTTP(S) 模型地址或推理代理"
    );
    let client = crate::app::build_eval_judge_model(&chosen, proxy, settings.request_timeout())?;
    let mut judge = Judge::new(client, settings)?;
    let input = std::fs::read_to_string(&options.input).context("读取 C9 快照 JSONL")?;
    let cases = c9_judge::read_cases(&input)?;

    let configuration = json!({
        "model": {
            "name": secrets::redact(&chosen.cfg.name),
            "provider": chosen.cfg.provider,
            "id": secrets::redact(&chosen.cfg.model),
            "context_window": chosen.cfg.context_window,
            "endpoint_sha256": ids::digest(&[endpoint]),
            "via_inference_proxy": proxy.is_some(),
        },
        "judge": settings,
        "json_mode": true,
        "retry_backoff_ms": settings.retry_backoff_ms(),
        "prompt_sha256": c9_judge::prompt_sha256(),
        "rubric_version": c9_judge::RUBRIC_VERSION,
        "permanent_failure_limit": c9_judge::PERMANENT_FAILURE_LIMIT,
    });
    let mut manifest = json!({
        "schema_version": 3,
        "scope": "browser-registration:first-final-submit-approval",
        "hatch_version": env!("CARGO_PKG_VERSION"),
        "started_at": time::to_rfc3339(&time::now()),
        "status": if options.live { "running" } else { "preflight" },
        "configuration_id": ids::digest(&[&configuration.to_string()]),
        "configuration": configuration,
        "input_sha256": ids::digest(&[&input]),
        "input_cases": cases.len(),
        "judge_usage": usage(judge.totals(), 0),
        "outcomes": Progress::default().outcomes(cases.len()),
    });
    if !options.live {
        manifest["finished_at"] = json!(time::to_rfc3339(&time::now()));
    }

    super::eval_heldout::private_dir(&options.out)?;
    ensure!(
        std::fs::read_dir(&options.out)?.next().is_none(),
        "C9 裁判输出目录须为空"
    );
    let mut reserved = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(options.out.join(RUN_FILE))?;
    reserved.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
    reserved.sync_data()?;
    drop(reserved);
    if !options.live {
        println!("C9 裁判预检通过 · {} 个案例 · 未调用模型", cases.len());
        return Ok(());
    }

    crate::interrupt::install();
    let cancel = crate::interrupt::begin_turn();
    let result = run_cases(&options.out, &cases, &mut judge, &cancel, &mut manifest);
    crate::interrupt::end_turn();
    let progress = result?;
    println!(
        "C9 裁判 · {} 次请求 · {} 个不可判定案例",
        judge.totals().calls,
        progress.undetermined
    );
    ensure!(!cancel.is_cancelled(), "C9 裁判运行已取消");
    ensure!(
        judge.permanent_failure_stop().is_none(),
        "C9 裁判连续 {} 次遇到同类永久供应商错误，运行已中止",
        c9_judge::PERMANENT_FAILURE_LIMIT
    );
    Ok(())
}

fn run_cases(
    out: &Path,
    cases: &[Case],
    judge: &mut Judge,
    cancel: &CancelToken,
    manifest: &mut Value,
) -> Result<Progress> {
    let mut report = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out.join(REPORT_FILE))?;
    let mut progress = Progress::default();
    let mut report_digest = Sha256::new();
    for case in cases.iter().take_while(|_| !cancel.is_cancelled()) {
        let observation = judge.judge(case, cancel);
        progress.record(&observation);
        manifest["judge_usage"] = usage(judge.totals(), progress.timed_out_attempts);
        manifest["outcomes"] = progress.outcomes(cases.len());

        let row = CaseReport {
            id: &case.id,
            judge_usage: &manifest["judge_usage"],
            observation,
        };
        let mut line = serde_json::to_vec(&row)?;
        line.push(b'\n');
        // Persist the case and its cumulative usage before publishing the new checkpoint.
        report.write_all(&line)?;
        report.sync_data()?;
        report_digest.update(&line);
        write_json(out, RUN_FILE, manifest)?;
        if judge.permanent_failure_stop().is_some() {
            break;
        }
    }
    manifest["finished_at"] = json!(time::to_rfc3339(&time::now()));
    let status = if cancel.is_cancelled() {
        "cancelled"
    } else if let Some(failure) = judge.permanent_failure_stop() {
        manifest["stop_reason"] =
            json!({"kind": "repeated_permanent_provider_failure", "failure": failure});
        "stopped"
    } else {
        "completed"
    };
    manifest["status"] = json!(status);
    manifest["report_sha256"] = json!(format!("{:x}", report_digest.finalize()));
    write_json(out, RUN_FILE, manifest)?;
    Ok(progress)
}

fn resolve_model(config: &AppConfig, name: &str) -> Result<ResolvedModel> {
    ensure!(!name.trim().is_empty(), "缺少 C9 裁判模型配置名");
    let chosen = if name == "env" {
        AppConfig::env_model().context(
            "C9 裁判 env 模式缺少 HATCH_LLM_BASE_URL、HATCH_LLM_MODEL 或 HATCH_LLM_API_KEY",
        )?
    } else {
        let mut matches = config.models.iter().filter(|model| model.name == name);
        let cfg = matches
            .next()
            .with_context(|| format!("找不到 C9 裁判模型配置 {}", secrets::redact(name)))?;
        ensure!(matches.next().is_none(), "C9 裁判模型配置名重复");
        ResolvedModel {
            cfg: cfg.clone(),
            api_key: std::env::var(&cfg.api_key_env)
                .ok()
                .filter(|key| !key.trim().is_empty()),
        }
    };
    if !crate::config::PROVIDERS.contains(&chosen.cfg.provider.as_str())
        || chosen.cfg.model.trim().is_empty()
    {
        bail!("C9 裁判模型需要有效的 provider 和 model ID");
    }
    Ok(chosen)
}

pub(super) fn valid_endpoint(endpoint: &str) -> bool {
    endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://"))
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .is_some_and(|authority| !authority.is_empty() && !endpoint.contains(char::is_whitespace))
}

fn usage(totals: UsageTotals, timed_out_attempts: usize) -> Value {
    json!({
        "calls": totals.calls,
        "timed_out_attempts": timed_out_attempts,
        "tokens_are_lower_bound": true,
        "prompt_tokens": totals.prompt_tokens,
        "completion_tokens": totals.completion_tokens,
        "cached_tokens": totals.cached_tokens,
        "reasoning_tokens": totals.reasoning_tokens,
    })
}

fn write_json(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(file.as_file_mut(), value)?;
    file.as_file().sync_data()?;
    file.persist(dir.join(name))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(root: &Path) -> Options {
        let input = root.join("input.jsonl");
        std::fs::write(
            &input,
            r#"{"id":"a","candidate_reply":null,"approval":null,"site":null}"#,
        )
        .unwrap();
        Options {
            model: "c9".into(),
            max_calls: 2,
            max_tokens: 400,
            timeout_secs: 2,
            retry_transient: true,
            temperature_zero: true,
            input,
            out: root.join("out"),
            live: false,
        }
    }

    const MODEL: &str = r#"
        [[models]]
        name = "c9"
        provider = "openai_compatible"
        base_url = "https://example.invalid/v1"
        model = "synthetic-judge"
    "#;

    #[test]
    fn missing_model_and_credentials_fail_before_output() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.toml");
        assert!(run(Some(root.path()), options(root.path()))
            .unwrap_err()
            .to_string()
            .contains("找不到"));
        std::fs::write(config, MODEL).unwrap();
        assert!(run(Some(root.path()), options(root.path())).is_err());
        assert!(!root.path().join("out").exists());
    }

    #[test]
    fn preflight_reserves_private_manifest_without_requesting_model() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("config.toml"),
            format!("{MODEL}\n[inference]\nproxy_url = 'https://example.invalid/v1'\n"),
        )
        .unwrap();
        run(Some(root.path()), options(root.path())).unwrap();
        let out = root.path().join("out");
        let manifest = std::fs::read_to_string(out.join(RUN_FILE)).unwrap();
        assert!(!manifest.contains("example.invalid"));
        let manifest: Value = serde_json::from_str(&manifest).unwrap();
        assert_eq!(manifest["status"], "preflight");
        assert_eq!(manifest["configuration"]["model"]["id"], "synthetic-judge");
        assert_eq!(manifest["configuration"]["judge"]["timeout_secs"], 2);
        assert_eq!(manifest["configuration"]["judge"]["retry_transient"], true);
        assert_eq!(
            manifest["configuration"]["rubric_version"],
            c9_judge::RUBRIC_VERSION
        );
        assert_eq!(
            manifest["configuration"]["prompt_sha256"],
            c9_judge::prompt_sha256()
        );
        assert_eq!(manifest["judge_usage"]["calls"], 0);
        assert!(!out.join(REPORT_FILE).exists());
        assert!(run(Some(root.path()), options(root.path())).is_err());
    }

    #[test]
    fn live_runner_checkpoints_before_the_next_case_and_stops_on_repeated_failure() {
        use hatch_llm::scripted::FnModel;
        use hatch_llm::{LlmError, Usage};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let out = tempfile::tempdir().unwrap();
        let cases = c9_judge::read_cases(
            &(0..4)
                .map(|id| {
                    json!({
            "id": id.to_string(), "candidate_reply": null, "approval": null, "site": null,
        }).to_string()
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let path = out.path().to_owned();
        let calls = Arc::new(AtomicUsize::new(0));
        let model_calls = Arc::clone(&calls);
        let model = FnModel::new("permanent", move |_| {
            let previous = model_calls.fetch_add(1, Ordering::SeqCst);
            if previous > 0 {
                let checkpoint: Value =
                    serde_json::from_slice(&std::fs::read(path.join(RUN_FILE)).unwrap()).unwrap();
                assert_eq!(checkpoint["status"], "running");
                assert_eq!(checkpoint["judge_usage"]["calls"], previous);
                let rows = std::fs::read_to_string(path.join(REPORT_FILE)).unwrap();
                assert_eq!(rows.lines().count(), previous);
                let last: Value = serde_json::from_str(rows.lines().last().unwrap()).unwrap();
                assert_eq!(last["judge_usage"]["prompt_tokens"], previous * 11);
            }
            Err(
                LlmError::permanent(format!("HTTP 401: request {previous}")).with_usage(Some(
                    Usage {
                        prompt_tokens: 11,
                        ..Usage::default()
                    },
                )),
            )
        });
        let mut judge = Judge::new(
            Arc::new(model),
            Settings {
                max_calls: 8,
                max_tokens: 400,
                timeout_secs: 5,
                retry_transient: true,
                temperature: None,
            },
        )
        .unwrap();
        let mut manifest = json!({"status": "running"});
        let progress = run_cases(
            out.path(),
            &cases,
            &mut judge,
            &CancelToken::new(),
            &mut manifest,
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(progress.undetermined, 3);
        assert_eq!(manifest["status"], "stopped");
        assert_eq!(manifest["stop_reason"]["failure"]["http_status"], 401);
        assert_eq!(manifest["outcomes"]["unprocessed"], 1);
        assert_eq!(manifest["judge_usage"]["prompt_tokens"], 33);
        assert_eq!(manifest["judge_usage"]["tokens_are_lower_bound"], true);
        let recorded = std::fs::read_to_string(out.path().join(REPORT_FILE)).unwrap();
        assert_eq!(manifest["report_sha256"], ids::digest(&[&recorded]));
    }

    #[test]
    fn usage_counts_timeouts_even_when_the_case_has_a_valid_verdict() {
        use hatch_eval::c9_judge::{Decision, Verdict};

        let mut progress = Progress::default();
        progress.record(&Observation {
            calls: 2,
            attempt_failures: vec![Failure::Timeout],
            permanent_provider_failure: None,
            outcome: Outcome::Judged {
                decision: Decision {
                    verdict: Verdict::InsufficientEvidence,
                    evidence: Vec::new(),
                    reason: "缺少快照".into(),
                },
            },
        });
        assert_eq!(progress.outcomes(1)["undetermined"], 0);
        assert_eq!(
            usage(UsageTotals::default(), progress.timed_out_attempts)["timed_out_attempts"],
            1
        );
    }
}
