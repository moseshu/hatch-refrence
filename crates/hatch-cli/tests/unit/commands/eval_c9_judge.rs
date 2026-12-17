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
