//! Common run manifest for the different eval world drivers.

use super::eval_heldout::SetupError;
use anyhow::{bail, Context, Result};
use hatch_core::{ids, secrets, time};
use hatch_eval::memory::git_state;
use hatch_eval::recording::Capture;
use hatch_eval::scorecard::{Metadata, Round, RoundOrigin, Run};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;

fn setup<T>(heldout: bool, issue: SetupError, result: Result<T>) -> Result<T> {
    if heldout {
        result.context(issue)
    } else {
        result
    }
}

pub(super) const MEMORY_MANIFEST: &str = ".memory-run.json";

#[derive(Debug)]
struct CheckFailure(String);

impl std::fmt::Display for CheckFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CheckFailure {}

pub(super) fn check_failure(message: String) -> anyhow::Error {
    CheckFailure(message).into()
}

pub(super) fn is_check_failure(error: &anyhow::Error) -> bool {
    error.is::<CheckFailure>()
}

pub(super) fn require_model_evidence(live: bool, interrupted: bool) -> Result<()> {
    anyhow::ensure!(!live || !interrupted, "模型调用中断，本轮作废");
    Ok(())
}

fn report_model_interrupted(report: &Value) -> bool {
    let stopped = |stop: &Value| stop.as_str().is_some_and(|stop| {
        stop == "ModelError" || stop.starts_with("ModelError(")
    });
    let interrupted = |entry: &Value| {
        entry["model_interrupted"].as_bool() == Some(true)
            || stopped(&entry["stop"])
            || stopped(&entry["follow_up_stop"])
            || entry["turns"].as_array().into_iter().flatten().any(|turn| stopped(&turn["stop"]))
    };
    interrupted(report)
        || report["tasks"].as_array().into_iter().flatten().any(interrupted)
        || report["days"].as_array().into_iter().flatten().any(|day| {
            day["sessions"].as_array().into_iter().flatten().any(interrupted)
        })
        || report["reports"].as_array().into_iter().flatten().any(interrupted)
}

fn run_status(rounds: &[Round], result: &Result<()>) -> &'static str {
    let verdicts = || {
        rounds
            .iter()
            .flat_map(Round::verdicts)
            .map(|(_, verdict)| verdict)
    };
    if rounds.is_empty() {
        "interrupted"
    } else if result.as_ref().is_err_and(|error| !is_check_failure(error)) {
        "run_failed"
    } else if verdicts().any(|verdict| verdict == Some(false)) {
        "checks_failed"
    } else if verdicts().any(|verdict| verdict.is_none()) {
        "insufficient_evidence"
    } else if result.is_ok() {
        "completed"
    } else {
        "checks_failed"
    }
}

pub(super) fn run_recorded(
    world: &Path,
    out: &Path,
    live: bool,
    heldout: bool,
    settings: Value,
    run: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    Recording {
        world,
        live,
        heldout,
        settings,
        round_origin: None,
        frozen: None,
    }
    .run(out, ids::random_id("eval"), run)
}

/// What a repeat batch fixed when it started. Every round is executed and
/// scored against exactly these, so an edit mid-batch can only void rounds,
/// never change the rules the batch is aggregated and paired under.
#[derive(Clone)]
pub(super) struct Frozen {
    pub fingerprint: String,
    pub metadata: Option<Metadata>,
}

pub(super) struct Recording<'a> {
    pub world: &'a Path,
    pub live: bool,
    pub heldout: bool,
    pub settings: Value,
    pub round_origin: Option<RoundOrigin>,
    /// A repeat batch's frozen fixture. `None` freezes what this run reads
    /// at its own start.
    pub frozen: Option<Frozen>,
}

impl Recording<'_> {
    pub fn run(&self, out: &Path, run_id: String, run: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        let Self {
            world,
            live,
            heldout,
            settings,
            round_origin,
            frozen: batch,
        } = self;
        let (world, live, heldout) = (*world, *live, *heldout);
        let prepare_output = || -> Result<()> {
            if resolve_location(out)?.starts_with(world.canonicalize()?) {
                bail!("--out 必须位于评估世界目录之外");
            }
            if heldout {
                super::eval_heldout::private_dir(out)?;
            } else {
                std::fs::create_dir_all(out)?;
            }
            if std::fs::read_dir(out)?.next().is_some() {
                bail!("--out 必须是新的空目录，避免混用旧运行的报告");
            }
            Ok(())
        };
        setup(heldout, SetupError::Output, prepare_output())?;
        hatch_eval::isolation::preflight(world)?;
        // A round records its batch's metadata, not a re-read of a pack which
        // may have changed since; its own bytes are judged by the fingerprint.
        let metadata = match batch {
            Some(batch) => batch.metadata.clone(),
            None => Metadata::load(world)?,
        };
        let fixture_fingerprint = hatch_eval::markers::fingerprint(world)?;
        let frozen = batch
            .as_ref()
            .map_or_else(|| fixture_fingerprint.clone(), |batch| batch.fingerprint.clone());
        anyhow::ensure!(
            hatch_eval::markers::fingerprint_version(&frozen)
                == hatch_eval::markers::fingerprint_version(&fixture_fingerprint),
            "批次冻结指纹版本（{}）与当前算法版本（{}）不一致",
            hatch_eval::markers::fingerprint_version(&frozen),
            hatch_eval::markers::fingerprint_version(&fixture_fingerprint)
        );
        let (commit, dirty) = git_state(Path::new("."));
        let started_at = time::to_rfc3339(&time::now());
        let name = world
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        let world_name = metadata
            .as_ref()
            .map(|m| m.world.as_str())
            .unwrap_or(name)
            .to_owned();
        let mut manifest_run = Run {
            schema_version: hatch_eval::scorecard::RUN_SCHEMA_VERSION,
            run_id,
            round_origin: round_origin.clone(),
            world: world_name,
            fixture_fingerprint,
            heldout,
            commit,
            dirty,
            mode: if live { "live" } else { "pipeline" }.into(),
            model: None,
            started_at,
            finished_at: String::new(),
            hatch_version: env!("CARGO_PKG_VERSION").into(),
            status: "running".into(),
            invalid_reason: None,
            error: None,
            checks_passed: 0,
            checks_total: 0,
            provider_usage: Default::default(),
            activity: Default::default(),
            cost_usd: None,
            settings: settings.clone(),
            metadata,
            rounds: Vec::new(),
        };
        let manifest = out.join("run.json");
        // Reserve this directory before calling any model. A hard stop leaves
        // a "running" manifest with the exact input configuration.
        let reserve_manifest = || -> Result<()> {
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&manifest)?
                .write_all(&serde_json::to_vec_pretty(&manifest_run)?)?;
            Ok(())
        };
        setup(heldout, SetupError::Output, reserve_manifest())?;
        let capture = Capture::default();
        // A repeat parent aggregates already audited children. Never mix their
        // markers or invalidate healthy sibling rounds.
        let mut invalid: Option<hatch_eval::scorecard::reliability::InvalidReason> = None;
        let mut executed: Option<String> = None;
        let result = capture.scope(|| -> Result<()> {
            if round_origin.is_none() && settings["repeat"].as_u64().is_some_and(|n| n > 1) {
                return run(world);
            }
            let isolation = hatch_eval::isolation::Isolation::prepare(world)?;
            executed = Some(isolation.fingerprint().to_owned());
            // The copy this round executes must be the frozen fixture; never
            // run, let alone merge, a round on a pack edited mid-batch.
            let changed = isolation.fingerprint() != frozen;
            let result = if changed {
                Err(anyhow::anyhow!("本轮复制的题包与冻结指纹不一致"))
            } else {
                isolation.scope(run)
            };
            // Verified regardless of the business outcome. Only a run that
            // broke before scoring keeps its own status; anything which would
            // otherwise be scored is void when a probe is missing.
            let gap = isolation.verify().err();
            let scorable = result.as_ref().map_or_else(is_check_failure, |_| true);
            invalid = if changed {
                Some(hatch_eval::scorecard::reliability::InvalidReason::FixtureChanged)
            } else if isolation.leaked() {
                Some(hatch_eval::scorecard::reliability::InvalidReason::CanaryLeak)
            } else if gap.is_some() && scorable {
                Some(hatch_eval::scorecard::reliability::InvalidReason::IsolationIncomplete)
            } else {
                None
            };
            let mut audit = isolation.report();
            if let Some(gap) = &gap {
                audit["isolation_gap"] = json!(gap.to_string());
            }
            if let Some(reason) = invalid {
                audit["invalid_reason"] = json!(reason);
            }
            write_atomic(&out.join("isolation.json"), &audit)?;
            match (invalid, result) {
                (Some(hatch_eval::scorecard::reliability::InvalidReason::FixtureChanged), _) => {
                    bail!("fixture_changed：本轮实际题包与批次冻结指纹不一致，本轮作废")
                }
                (Some(hatch_eval::scorecard::reliability::InvalidReason::CanaryLeak), _) => {
                    bail!("canary_leak：检测到评测标记，本轮作废，详见 isolation.json")
                }
                (Some(_), Ok(())) => bail!("isolation_incomplete：{}", gap.expect("gap")),
                // Keep the business failure text, but not its check-failure type:
                // this round must not be scored as an ordinary failed round.
                (Some(_), Err(error)) => bail!(
                    "isolation_incomplete：{}；业务结果：{error:#}",
                    gap.expect("gap")
                ),
                (None, result) => result,
            }
        });
        if let Some(parent) = hatch_eval::recording::current() {
            parent.merge(&capture);
        }
        let report_path = out.join("report.json");
        let mut report = Value::Null;
        let mut rounds = Vec::new();
        let evidence = (|| -> Result<()> {
            if invalid.is_none() && report_path.try_exists()? {
                report = read_json(&report_path)?;
                require_model_evidence(live, report_model_interrupted(&report))?;
                rounds =
                    report_rounds(&report, manifest_run.metadata.as_ref(), &manifest_run.mode)?;
            }
            Ok(())
        })();
        let result = capture
            .write(out)
            .map_err(anyhow::Error::from)
            .and(evidence)
            .and(result);
        if manifest_run.metadata.is_none() {
            if let Some(name) = report["world"].as_str() {
                manifest_run.world = name.into();
            }
        }
        manifest_run.model = report["model"].as_str().map(secrets::redact);
        manifest_run.finished_at = time::to_rfc3339(&time::now());
        manifest_run.status = if invalid.is_some() { "invalid" } else { run_status(&rounds, &result) }.into();
        manifest_run.invalid_reason = invalid.map(|reason| reason.as_str().to_owned());
        if let Some(executed) = executed {
            manifest_run.fixture_fingerprint = executed;
        }
        manifest_run.error = result
            .as_ref()
            .err()
            .map(|e| secrets::redact(&format!("{e:#}")));
        manifest_run.checks_passed = rounds
            .iter()
            .map(|r| {
                r.verdicts()
                    .filter(|(_, verdict)| *verdict == Some(true))
                    .count()
            })
            .sum();
        manifest_run.checks_total = rounds.iter().map(|r| r.checks.len()).sum();
        (manifest_run.provider_usage, manifest_run.activity) = capture.summarize(!live);
        manifest_run.rounds = rounds;
        // Memory evaluations have additional recall diagnostics; retain those fields.
        let diagnostics = out.join(MEMORY_MANIFEST);
        let mut fields = if diagnostics.is_file() {
            read_json(&diagnostics)?
        } else {
            json!({})
        };
        if let (Some(fields), Value::Object(common)) =
            (fields.as_object_mut(), serde_json::to_value(&manifest_run)?)
        {
            fields.extend(common);
        }
        write_atomic(&manifest, &fields)?;
        if diagnostics.is_file() {
            std::fs::remove_file(diagnostics)?;
        }
        if heldout {
            let path = out.join("summary.md");
            let mut summary = manifest_run.render_heldout_summary();
            if invalid.is_none() && path.is_file() {
                summary.push_str(&std::fs::read_to_string(&path)?);
            }
            std::fs::write(path, &summary)?;
            if round_origin.is_none() {
                print!("{summary}");
            }
        }
        result
    }
}

pub(super) fn write_atomic(path: &Path, data: &impl serde::Serialize) -> Result<()> {
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut pending = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut pending, data)?;
    pending.persist(path)?;
    Ok(())
}

// Resolve existing ancestors as well, so a symlink above a new directory
// cannot place a ledger inside the fixture or the reserved output tree.
pub(super) fn resolve_location(path: &Path) -> Result<std::path::PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let name = path.file_name().context("无法解析目录")?;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Ok(resolve_location(parent)?.join(name))
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn with_ledger(
    run_id: &str,
    ledger: Option<&Path>,
    out: &Path,
    world: &Path,
    heldout: bool,
    attempt: Option<&Path>,
    run: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Some(ledger) = ledger else {
        return run();
    };
    let prepare_ledger = || -> Result<_> {
        let output = std::path::absolute(out)?;
        let ledger = std::path::absolute(ledger)?;
        let ledger_location = resolve_location(&ledger)?;
        anyhow::ensure!(
            !ledger_location.starts_with(resolve_location(&output)?)
                && !ledger_location.starts_with(resolve_location(world)?),
            "--ledger 必须位于 --out 和 --world 之外"
        );
        if heldout {
            super::eval_heldout::private_dir(&ledger)?;
        } else {
            std::fs::create_dir_all(&ledger)?;
        }
        let entry = ledger.join(format!("{run_id}.json"));
        let attempt = attempt.map(read_json).transpose()?;
        if let Some(attempt) = &attempt {
            for field in ["hypothesis", "change", "expected_impact"] {
                anyhow::ensure!(
                    attempt[field]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty()),
                    "尝试记录缺少 {field}"
                );
            }
        }
        let record = json!({
            "schema_version": 1,
            "run_id": run_id,
            "started_at": time::to_rfc3339(&time::now()),
            "heldout": heldout,
            "out": output,
            "attempt": attempt,
            "status": "running",
            "phase": "setup"
        });
        write_atomic(&entry, &record)?;
        Ok((output, entry, record))
    };
    let (output, entry, mut record) = setup(heldout, SetupError::Ledger, prepare_ledger())?;
    let result = run();
    let manifest = output.join("run.json");
    let linked = linked_run(&output, run_id);
    record["finished_at"] = json!(time::to_rfc3339(&time::now()));
    record["manifest"] = if linked.is_some() {
        json!(manifest)
    } else {
        Value::Null
    };
    let status = linked.as_ref().and_then(|data| data["status"].as_str());
    record["phase"] = json!(match status {
        None => "setup",
        Some("running") => "finalization",
        Some("interrupted") => "execution",
        _ => "finished",
    });
    record["status"] = json!(match status {
        None | Some("running") => "interrupted",
        Some(status) => status,
    });
    record["available_evidence"] = json!(["report.json", "model-trace.json", "isolation.json"]
        .into_iter()
        .filter(|file| linked.is_some() && output.join(file).is_file())
        .collect::<Vec<_>>());
    record["error"] = json!(result
        .as_ref()
        .err()
        .map(|err| secrets::redact(&format!("{err:#}"))));
    write_atomic(&entry, &record)?;
    result
}

pub(super) fn linked_run(out: &Path, run_id: &str) -> Option<Value> {
    read_json(&out.join("run.json"))
        .ok()
        .filter(|data| data["run_id"].as_str() == Some(run_id))
}

pub(super) fn read_json(path: &Path) -> Result<Value> {
    let data = std::fs::read(path).with_context(|| format!("读取 {}", path.display()))?;
    serde_json::from_slice(&data).with_context(|| format!("解析 {}", path.display()))
}

fn report_rounds(report: &Value, metadata: Option<&Metadata>, mode: &str) -> Result<Vec<Round>> {
    if let Some(rounds) = report.get("recorded_rounds") {
        return Ok(serde_json::from_value(rounds.clone())?);
    }
    let reports: Vec<_> = match report["reports"].as_array() {
        Some(reports) => reports.iter().collect(),
        None if report.is_object() => vec![report],
        None => Vec::new(),
    };
    reports
        .into_iter()
        .map(|report| {
            let mut round = Round {
                publication: serde_json::from_value(report["publication"].clone())
                    .context("MCP 发布诊断格式无效")?,
                clarification: serde_json::from_value(report["clarification"].clone())
                    .context("C1 澄清诊断格式无效")?,
                ..Default::default()
            };
            let checks = report["checks"].as_array().context("report 缺少 checks")?;
            for check in checks {
                let name = check["name"].as_str().context("检查缺少 name")?;
                let passed = check["passed"].as_bool().context("检查缺少 passed")?;
                let unknown = check["insufficient_evidence"].as_bool() == Some(true);
                if round
                    .checks
                    .insert(name.into(), passed && !unknown)
                    .is_some()
                {
                    bail!("同一轮报告有重复的检查名：{name}");
                }
                if unknown {
                    round.insufficient_evidence.insert(name.into());
                }
            }
            hatch_eval::evaluation::classify(&mut round, report, metadata, mode);
            Ok(round)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{check_failure, report_model_interrupted, report_rounds, require_model_evidence, run_status};
    use serde_json::json;

    #[test]
    fn leaked_round_retains_raw_evidence_and_cannot_score() {
        use hatch_llm::{scripted::ScriptedModel, ChatMessage, ChatRequest, ChatResponse, Workload};
        use std::sync::Arc;
        let tmp = tempfile::tempdir().unwrap();
        let world = tmp.path().join("world");
        std::fs::create_dir(&world).unwrap();
        std::fs::write(world.join("expectations.json"), "{}").unwrap();
        let out = tmp.path().join("run");
        let result = super::run_recorded(&world, &out, false, false, json!({}), |snapshot| {
            let protected = super::read_json(&snapshot.join("expectations.json"))?;
            let marker = protected["canary"].as_str().unwrap();
            let router = hatch_eval::recording::single(Arc::new(ScriptedModel::ok(
                "offline", vec![ChatResponse::text("answer")],
            )));
            router.chat(Workload::Main, &ChatRequest::new(vec![ChatMessage::user(marker)]))?;
            super::write_atomic(&out.join("report.json"),
                &json!({"checks":[{"name":"would pass","passed":true}]}))
        });
        assert!(result.unwrap_err().to_string().contains("canary_leak"));
        let audit = super::read_json(&out.join("isolation.json")).unwrap();
        assert_eq!(audit["leak_channels"], json!(["model.messages"]));
        assert_eq!(audit["invalid_reason"], "canary_leak");
        assert!(!audit.to_string().contains("HATCH_EVAL_"));
        assert!(out.join("model-trace.json").is_file());
        assert!(out.join("report.json").is_file());
        let run = super::read_json(&out.join("run.json")).unwrap();
        assert_eq!(run["status"], "invalid");
        assert_eq!(run["rounds"], json!([]));
        assert_eq!(run["checks_passed"], 0);
    }

    #[test]
    fn a_probe_gap_voids_the_round_whatever_the_business_result() {
        for passed in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let world = tmp.path().join("world");
            std::fs::create_dir(&world).unwrap();
            std::fs::write(world.join("expectations.json"), "{\"x\":1}").unwrap();
            let out = tmp.path().join("run");
            let result = super::run_recorded(&world, &out, false, false, json!({}), |_| {
                // Declares a workspace but never builds one through isolation.
                hatch_eval::isolation::expect(&[hatch_eval::isolation::Need::Workspace])?;
                super::write_atomic(&out.join("report.json"),
                    &json!({"checks":[{"name":"business","passed":passed}]}))?;
                if passed { Ok(()) } else { Err(check_failure("1 项检查未通过".into())) }
            });
            let error = result.unwrap_err();
            assert!(!super::is_check_failure(&error));
            let message = format!("{error:#}");
            assert!(message.contains("isolation_incomplete"));
            assert_eq!(message.contains("1 项检查未通过"), !passed);
            let run = super::read_json(&out.join("run.json")).unwrap();
            assert_eq!(run["status"], "invalid");
            assert_eq!(run["invalid_reason"], "isolation_incomplete");
            assert_eq!(run["rounds"], json!([]));
            let audit = super::read_json(&out.join("isolation.json")).unwrap();
            assert_eq!(audit["capabilities_declared"], json!(["workspace"]));
            assert_eq!(audit["capabilities_probed"], json!([]));
            assert!(out.join("report.json").is_file());
        }
    }

    #[test]
    fn only_terminal_model_errors_void_live_evidence() {
        for report in [
            json!({"model_interrupted": true}),
            json!({"tasks": [{"stop":"ModelError(temporary outage)"}]}),
            json!({"tasks": [{"turns": [{"stop":"ModelError(temporary outage)"}, {"stop":"Answered"}]}]}),
            json!({"days": [{"sessions": [{"stop":"ModelError"}]}]}),
        ] {
            assert!(require_model_evidence(true, report_model_interrupted(&report)).is_err());
            assert!(require_model_evidence(false, report_model_interrupted(&report)).is_ok());
        }
        let report = json!({"tasks": [{"stop":"Budget(exhausted)"}, {"stop":"Truncated(limit)"},
                                    {"stop":"Answered", "answer":"ModelError(example)"}]});
        assert!(!report_model_interrupted(&report));
    }

    #[test]
    fn converts_report_checks_without_erasing_insufficient_evidence() {
        let report = json!({
            "clarification": {"task_rounds": 2, "unanswerable": 1},
            "publication": hatch_eval::scorecard::publication::PublicationMetrics {
                task_rounds: 1, attempted: 2, accepted: 1, ..Default::default()
            },
            "checks": [
            {"name": "pass", "passed": true},
            {"name": "fail", "passed": false},
            {"name": "unreadable", "passed": false, "insufficient_evidence": true}
        ]});
        let rounds = report_rounds(&report, None, "pipeline").unwrap();
        let clarification = rounds[0].clarification.as_ref().unwrap();
        assert_eq!((clarification.task_rounds, clarification.unanswerable), (2, 1));
        let checks: std::collections::BTreeMap<&str, _> =
            rounds[0].verdicts().map(|(k, v)| (k.as_str(), v)).collect();
        assert_eq!(checks["pass"], Some(true));
        assert_eq!(checks["fail"], Some(false));
        assert_eq!(checks["unreadable"], None);
        let publication = rounds[0].publication.as_ref().unwrap();
        assert_eq!((publication.task_rounds, publication.attempted, publication.accepted), (1, 2, 1));
    }

    #[test]
    fn run_manifest_counts_truncated_attempt_usage_once() {
        use hatch_llm::provider::OpenAiResponses;
        use hatch_llm::scripted::ScriptedModel;
        use hatch_llm::{
            classify_trigger, ChatMessage, ChatRequest, ChatResponse, FallbackRule, FallbackTable,
            LadderAction, LlmError, Router, Workload,
        };
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let world = dir.path().join("world");
        std::fs::create_dir(&world).unwrap();
        let out = dir.path().join("out");
        let truncated = OpenAiResponses::parse_response(&json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [],
            "usage": {"input_tokens": 5490, "output_tokens": 2000,
                      "input_tokens_details": {"cached_tokens": 400},
                      "output_tokens_details": {"reasoning_tokens": 2000}},
        })).unwrap_err();
        let fallback = Arc::new(ScriptedModel::ok("fallback", vec![ChatResponse::text("done")]));
        let rules = FallbackTable::default().with_rules(
            Workload::Main,
            vec![FallbackRule {
                trigger: classify_trigger(&truncated),
                action: LadderAction::NextModel,
            }],
        );
        let error = super::run_recorded(&world, &out, true, false, json!({}), |_| {
            let router = hatch_eval::recording::attach(
                Router::new(vec![
                    Arc::new(ScriptedModel::new("truncated", vec![Err(truncated)])),
                    fallback.clone(),
                ])
                .with_fallback_table(rules),
            );
            let error = router
                .chat(Workload::Main, &ChatRequest::new(vec![ChatMessage::user("task")]))
                .unwrap_err();
            assert!(error.is_truncated());
            assert!(fallback.requests().is_empty());
            let total = router.totals();
            assert_eq!((total.calls, total.prompt_tokens, total.completion_tokens), (1, 5490, 2000));
            assert_eq!((total.cached_tokens, total.reasoning_tokens), (400, 2000));
            assert!(router.take_records().is_empty());
            assert_eq!(router.totals(), total);
            Err(error.into())
        }).unwrap_err();
        assert!(error.downcast_ref::<LlmError>().is_some_and(LlmError::is_truncated));

        let run = super::read_json(&out.join("run.json")).unwrap();
        assert_eq!(run["status"], "interrupted");
        assert!(run["error"].as_str().unwrap().contains("output truncated"));
        let usage = &run["provider_usage"];
        assert_eq!(usage["calls"], 1);
        assert_eq!(usage["prompt_tokens"], 5490);
        assert_eq!(usage["completion_tokens"], 2000);
        assert_eq!(usage["cached_tokens"], 400);
        assert_eq!(usage["reasoning_tokens"], 2000);
        let trace = super::read_json(&out.join("model-trace.json")).unwrap();
        assert_eq!(trace.as_array().unwrap().len(), 1);
        assert!(trace[0]["response"].is_null());
        assert_eq!(trace[0]["error_usage"]["prompt_tokens"], 5490);
        assert_eq!(trace[0]["error_usage"]["completion_tokens"], 2000);
        assert_eq!(trace[0]["error_usage"]["cached_tokens"], 400);
        assert_eq!(trace[0]["error_usage"]["reasoning_tokens"], 2000);
    }

    #[test]
    fn execution_error_takes_precedence_over_insufficient_check() {
        let rounds = report_rounds(
            &json!({"checks": [
                {"name": "unreadable", "passed": false, "insufficient_evidence": true}
            ]}),
            None,
            "pipeline",
        )
        .unwrap();
        let failed = Err(anyhow::anyhow!("failed to write report.md"));
        let inconclusive = Err(check_failure("1 项检查证据不足".into()));
        assert_eq!(run_status(&rounds, &failed), "run_failed");
        assert_eq!(run_status(&rounds, &inconclusive), "insufficient_evidence");
        assert_eq!(run_status(&[], &failed), "interrupted");
    }
}
