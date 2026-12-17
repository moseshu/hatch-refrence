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
