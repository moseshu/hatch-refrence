use super::*;

#[test]
fn example_parses_and_validates() {
    let c = AppConfig::parse(EXAMPLE).unwrap();
    c.validate().unwrap();
    assert_eq!(c.models[0].provider, "openai_compatible");
    assert_eq!(c.mail.imap_host, "imap.126.com");
    assert_eq!(c.limits.max_calls_per_run, Some(100));
    assert_eq!(c.limits.max_output_tokens_per_run, None);
    let custom = AppConfig::parse("[limits]\nmax_output_tokens_per_run = 1200\n").unwrap();
    assert_eq!(custom.limits.max_output_tokens_per_run, Some(1200));
    assert_eq!(c.limits.max_tokens, Some(4_096));
    assert_eq!(c.browser.launch_timeout_secs, 30);
    assert!(!EXAMPLE.contains("sk-"), "example must not contain keys");
}

#[test]
fn output_token_limit_defaults_to_4096_and_respects_explicit_config() {
    let c = AppConfig::parse("[limits]\nmax_calls_per_run = 10\n").unwrap();
    assert_eq!(c.limits.max_tokens, Some(4_096));

    let c = AppConfig::parse("[limits]\nmax_tokens = 4000\n").unwrap();
    assert_eq!(c.limits.max_tokens, Some(4000));
}

#[test]
fn grader_budget_defaults_independently_and_requires_positive_values() {
    for text in ["", EXAMPLE, "[limits]\nmax_tokens = 4000"] {
        assert_eq!(AppConfig::parse(text).unwrap().limits.grader_max_tokens.get(), 16_384);
    }
    let c = AppConfig::parse("[limits]\ngrader_max_tokens = 8192").unwrap();
    assert_eq!(c.limits.grader_max_tokens.get(), 8192);
    assert_eq!(c.limits.max_tokens, Some(4096));
    for invalid in ["0", "-1", "4294967296"] {
        assert!(AppConfig::parse(&format!("[limits]\ngrader_max_tokens = {invalid}")).is_err());
    }
}

#[test]
fn context_engineering_config_parses_and_validates() {
    // §3.4: [agent] total_budget / window_ratio, [[models]] context_window.
    let c = AppConfig::parse(
        "[[models]]\nname = \"m\"\nprovider = \"openai_compatible\"\nbase_url = \"https://e\"\nmodel = \"m\"\ncontext_window = 128000\n[agent]\ntotal_budget = 32000\nwindow_ratio = 0.5\n",
    )
    .unwrap();
    c.validate().unwrap();
    assert_eq!(c.models[0].context_window, Some(128_000));
    assert_eq!(c.agent.total_budget, 32_000);
    assert_eq!(c.agent.window_ratio, 0.5);
    // Omitted = unknown window + 64k / 0.25 defaults.
    let c = AppConfig::parse("").unwrap();
    assert_eq!(c.models.len(), 0);
    assert_eq!(c.agent.total_budget, 64_000);
    assert_eq!(c.agent.window_ratio, 0.25);
}

#[test]
fn context_engineering_config_rejects_degenerate_values() {
    let bad = AppConfig::parse("[agent]\ntotal_budget = 0\n").unwrap();
    assert!(bad.validate().is_err());
    for ratio in ["0", "1.5", "-0.25"] {
        let bad = AppConfig::parse(&format!("[agent]\nwindow_ratio = {ratio}\n")).unwrap();
        assert!(bad.validate().is_err(), "ratio {ratio} must be rejected");
    }
    let bad = AppConfig::parse(
        "[[models]]\nname = \"m\"\nprovider = \"openai_compatible\"\nbase_url = \"https://e\"\nmodel = \"m\"\ncontext_window = 0\n",
    )
    .unwrap();
    assert!(bad.validate().is_err());
}

#[test]
fn artifact_quota_defaults_file_and_env() {
    let c = AppConfig::parse("").unwrap();
    let q = c.artifact_quota();
    assert_eq!(q.max_artifacts, 200);
    assert_eq!(q.max_total_bytes, 100 * 1024 * 1024);
    assert_eq!(q.max_file_bytes, 5 * 1024 * 1024);
    let c = AppConfig::parse("[artifacts]\nmax_artifacts = 10\nmax_file_bytes = 0\n").unwrap();
    let q = c.artifact_quota();
    assert_eq!(q.max_artifacts, 10);
    assert_eq!(q.max_file_bytes, 0, "0 means unlimited");
    assert_eq!(
        q.max_total_bytes,
        100 * 1024 * 1024,
        "unset field keeps its default"
    );
    // Env wins over the file; an unparseable value is ignored.
    // (Names are unique to this feature; no other test reads them.)
    let prev = std::env::var("HATCH_ARTIFACT_MAX_COUNT").ok();
    std::env::set_var("HATCH_ARTIFACT_MAX_COUNT", "3");
    std::env::set_var("HATCH_ARTIFACT_MAX_TOTAL_BYTES", "bogus");
    let q = c.artifact_quota();
    assert_eq!(q.max_artifacts, 3);
    assert_eq!(q.max_total_bytes, 100 * 1024 * 1024);
    match prev {
        Some(v) => std::env::set_var("HATCH_ARTIFACT_MAX_COUNT", v),
        None => std::env::remove_var("HATCH_ARTIFACT_MAX_COUNT"),
    }
    std::env::remove_var("HATCH_ARTIFACT_MAX_TOTAL_BYTES");
}

#[test]
fn defaults_and_bad_values() {
    let c = AppConfig::parse("").unwrap();
    assert_eq!(c.user.timezone, "Asia/Shanghai");
    assert_eq!(
        c.mail.sender, "outbox",
        "default sender never sends real mail"
    );
    let gmail = AppConfig::parse("[mail]\nsender = \"gmail\"\n").unwrap();
    assert_eq!(gmail.mail.sender, "gmail");
    let bad = AppConfig::parse("[policy]\npayment = \"silent\"\nwarp = \"x\"").unwrap();
    assert!(bad.validate().is_err());
    assert!(!c.limits.stream, "streaming is opt-in");
}

#[test]
fn every_protocol_is_accepted_and_unknown_ones_rejected() {
    for p in PROVIDERS {
        let text = format!("[[models]]\nname = \"x\"\nprovider = \"{p}\"\nbase_url = \"https://e\"\nmodel = \"m\"\n");
        AppConfig::parse(&text).unwrap().validate().unwrap();
    }
    let bad = "[[models]]\nname = \"x\"\nprovider = \"openai_realtime\"\nbase_url = \"\"\nmodel = \"m\"\n";
    assert!(AppConfig::parse(bad).unwrap().validate().is_err());
}

#[test]
fn routing_cache_ttl_and_fallback_validation() {
    // Valid: Anthropic TTLs only, known workloads/triggers/actions.
    let ok = "[routing.cache_ttl_secs]\nbrief = 300\nfeed = 3600\n[[routing.fallback]]\nworkload = \"main\"\ntrigger = \"server_error\"\naction = \"stop\"\n";
    AppConfig::parse(ok).unwrap().validate().unwrap();
    let c = AppConfig::parse("").unwrap();
    assert!(!c.feed.prompt.is_empty(), "feed prompt defaults to the built-in prompt");
    assert!(c.routing.cache_ttl_secs.is_empty());
    // TTLs other than 300/3600 are rejected (Anthropic accepts nothing else).
    let bad_ttl = "[routing.cache_ttl_secs]\nbrief = 600\n";
    assert!(AppConfig::parse(bad_ttl).unwrap().validate().is_err());
    let bad_w = "[routing.cache_ttl_secs]\nnope = 300\n";
    assert!(AppConfig::parse(bad_w).unwrap().validate().is_err());
    let bad_t = "[[routing.fallback]]\nworkload = \"main\"\ntrigger = \"explode\"\naction = \"stop\"\n";
    assert!(AppConfig::parse(bad_t).unwrap().validate().is_err());
    let bad_a = "[[routing.fallback]]\nworkload = \"main\"\ntrigger = \"timeout\"\naction = \"panic\"\n";
    assert!(AppConfig::parse(bad_a).unwrap().validate().is_err());
}

#[test]
fn caldav_config_validation() {
    // Unset = off, no error.
    assert!(AppConfig::parse("").unwrap().caldav_settings().is_none());
    // https is fine; http needs allow_http + loopback.
    let ok = "[caldav]\nserver_url = \"https://cal.example.com/\"\nusername = \"u\"\ntoken_ref = \"caldav\"\n";
    let c = AppConfig::parse(ok).unwrap();
    c.validate().unwrap();
    assert!(c.caldav_settings().is_some());
    let bad = "[caldav]\nserver_url = \"http://cal.example.com/\"\n";
    assert!(AppConfig::parse(bad).unwrap().validate().is_err());
    let mock = "[caldav]\nserver_url = \"http://127.0.0.1:8090/\"\nallow_http = true\n";
    AppConfig::parse(mock).unwrap().validate().unwrap();
    // http + allow_http but a non-loopback host is still rejected.
    let bad2 = "[caldav]\nserver_url = \"http://cal.example.com/\"\nallow_http = true\n";
    assert!(AppConfig::parse(bad2).unwrap().validate().is_err());
    // Invalid token_ref name is rejected (never a value in config).
    let bad3 =
        "[caldav]\nserver_url = \"https://cal.example.com/\"\ntoken_ref = \"has space\"\n";
    assert!(AppConfig::parse(bad3).unwrap().validate().is_err());
}
