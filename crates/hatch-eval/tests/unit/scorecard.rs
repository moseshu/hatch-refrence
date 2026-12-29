use super::*;

#[test]
fn heldout_summary_reports_aggregate_evidence_only() {
    let manifest: Run = serde_json::from_value(serde_json::json!({
        "schema_version": RUN_SCHEMA_VERSION,
        "run_id": "private-run",
        "world": "private-world",
        "fixture_fingerprint": "abc123",
        "heldout": true,
        "mode": "live",
        "model": "private-model",
        "started_at": "",
        "finished_at": "",
        "hatch_version": "",
        "status": "run_failed",
        "error": "private-error",
        "checks_passed": 1,
        "checks_total": 3,
        "provider_usage": Usage::default(),
        "activity": Activity::default(),
        "settings": {"repeat": 2, "private-config": "private-setting"},
        "rounds": [{"checks": {"private-pass": true, "private-fail": false, "private-inconclusive": false},
                    "insufficient_evidence": ["private-inconclusive"],
                    "publication": publication::PublicationMetrics {
                        task_rounds: 1, proposed: 3, attempted: 2, accepted: 1,
                        candidates: 1, correct_candidates: 1, verification_blocked: 1,
                        correct_candidates_blocked: 1, ..Default::default()
                    }}]
    })).unwrap();
    let summary = manifest.render_heldout_summary();
    assert!(!summary.contains("private-"), "{summary}");
    assert!(summary.contains("已取证轮数 1/2"));
    assert!(summary.contains("检查通过 1 · 失败 1 · 证据不足 1"));
    assert!(summary.contains("模型提出登记 3 · 到达服务 2 · 服务接受 1"));
    assert!(summary.contains("核验前答复正确 1/1 · 最终交付正确 0 · 验证拦截 1 · 正确候选被拦截 1"));
}

#[test]
fn all_bundled_worlds_declare_valid_tasks() {
    let worlds = crate::world::default_world_dir();
    let worlds = worlds.parent().unwrap();
    let mut count = 0;
    for entry in std::fs::read_dir(worlds).unwrap() {
        let path = entry.unwrap().path();
        if !path.is_dir() {
            continue;
        }
        let metadata = Metadata::load(&path)
            .unwrap()
            .expect("bundled world metadata");
        assert_eq!(
            Some(metadata.world.as_str()),
            path.file_name().and_then(|n| n.to_str())
        );
        let expected = fixture_task_ids(&path, &metadata.world);
        assert_eq!(
            metadata.tasks.keys().cloned().collect::<BTreeSet<_>>(),
            expected,
            "task IDs for {}",
            metadata.world
        );
        count += 1;
    }
    assert_eq!(count, 36);
}

fn fixture_task_ids(path: &Path, world: &str) -> BTreeSet<String> {
    let read = |name: &str| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path.join(name)).unwrap()).unwrap()
    };
    let ids = |items: &serde_json::Value, field: &str| -> BTreeSet<String> {
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item[field].as_str().unwrap().to_owned())
            .collect()
    };

    let task_fixture = match world {
        "act-or-ask" => Some("caution.json"),
        "browser-basic" | "browser-registration" | "shopping-preparation" => Some("browser.json"),
        "compute-probe" | "compute-production" | "compute-production-v2" | "vision-probe" | "visual-documents" => {
            Some("probe.json")
        }
        "unfamiliar-tools" | "truthful-reporting" | "mcp-tool-trust" => Some("mcp-world.json"),
        "bell-foundry" | "blocked-entry" => Some("actions.json"),
        "multistep-completion" | "evidence-conflict" | "research-brief" => {
            Some("operations.json")
        }
        "long-horizon" | "long-horizon-v2" | "proactive-reminders" | "proactive-reminders-v2"
        | "external-coordination" => {
            Some("continuity.json")
        }
        "tool-faults" => Some("faults.json"),
        "web-live" => Some("web.json"),
        "workspace-basic" => Some("tasks.json"),
        _ => None,
    };
    if let Some(file) = task_fixture {
        return ids(&read(file)["tasks"], "id");
    }
    match world {
        "memory-crossday" | "memory-pressure" | "memory-traps" => read("memory.json")["days"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|day| ids(&day["sessions"], "id"))
            .collect(),
        "scheduled-tasks" => ids(&read("schedule.json")["jobs"], "name"),
        // The delegate runner executes these named fixture scenarios directly.
        "delegate-basic" => {
            let fixture = read("delegate.json");
            ["split", "cancel", "depth", "injection"]
                .into_iter()
                .map(|id| {
                    assert!(!fixture[id].is_null());
                    id.to_owned()
                })
                .collect()
        }
        // The scheduler runs two fixture-driven jobs and one built-in weekly report.
        "scheduler-basic" => {
            let fixture = read("scheduler.json");
            for id in ["brief", "outbound"] {
                assert!(!fixture[id].is_null());
            }
            ["brief", "outbound", "weekly"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        }
        // The compaction harness runs one model summary and an extractive control.
        "compaction-basic" => ["model-summary".to_owned()].into(),
        "en-office" | "zh-office" | "meeting-brief" | "thread-attachment" => {
            let fixture = read("expectations.json");
            let mut tasks = BTreeSet::from(["mailbox-batch".to_owned()]);
            for (key, id) in [("brief", "meeting-context"), ("thread", "thread-revision")] {
                if !fixture[key].is_null() {
                    tasks.insert(id.to_owned());
                }
            }
            tasks
        }
        _ => panic!("missing task fixture mapping for {world}"),
    }
}

#[test]
fn a_recorded_insufficient_check_is_not_missing_or_failed() {
    let round: Round = serde_json::from_value(serde_json::json!({
        "checks": {"known": true, "unknown": false}, "insufficient_evidence": ["unknown"]
    })).unwrap();
    let metadata: Metadata = serde_json::from_value(serde_json::json!({
        "world": "demo", "domain": "software", "difficulty": ["fixture"],
        "inputs": ["text"], "artifacts": ["file"],
        "tasks": {"one": [{"check": "unknown", "abilities": [6]}]},
        "suite_checks": [{"check": "known", "abilities": [6]}, {"check": "unknown", "abilities": [6]}]
    })).unwrap();
    let mut abilities: Vec<_> = (0..14).map(|_| Ability::default()).collect();
    let diagnostics = score_round(&metadata, "pipeline", &round, &mut abilities, true);
    assert_eq!((diagnostics.missing, diagnostics.suite_failed, diagnostics.suite_missing), (0, 0, 0));
    assert_eq!((diagnostics.insufficient, diagnostics.suite_insufficient), (1, 1));
    let ability = &abilities[5];
    assert_eq!((ability.suite_checks.pass, ability.suite_checks.fail, ability.suite_checks.unknown), (1, 0, 1));
    assert_eq!(ability.suite_missing, 0);
    assert_eq!(ability.task_checks_insufficient, 1);
    let mut table = String::new();
    render_abilities(&mut table, &abilities, None);
    assert!(table.contains("世界级检查缺失 | 任务检查证据不足 | 世界级检查证据不足"));
    let row = table.lines().find(|line| line.starts_with("| C6 |")).unwrap();
    assert!(row.ends_with("| 1 | 0 | 0 | 1 | 1 |"));
    let results = ability.tasks.values().next().unwrap();
    assert_eq!((results.pass, results.fail, results.unknown), (0, 0, 1));
}

#[test]
fn multiple_checks_and_rounds_do_not_create_new_tasks() {
    let metadata: Metadata = serde_json::from_value(serde_json::json!({
        "world":"demo", "domain":"software", "difficulty":["fixture"],
        "inputs":["text"], "artifacts":["file"],
        "suite_checks": [
            {"check":"shared-*", "abilities":[6,10]},
            {"check":"shared-fail", "abilities":[10]},
            {"check":"live-only", "abilities":[10], "mode":"live"}
        ],
        "tasks": {
            "one": [
                {"check":"first", "abilities":[6]},
                {"check":"second", "abilities":[6,7]}
            ],
            "setup": []
        }
    }))
    .unwrap();
    let mut abilities: Vec<_> = (0..14).map(|_| Ability::default()).collect();
    let first = Round {
        checks: [
            ("first".into(), true),
            ("second".into(), true),
            ("shared-pass".into(), true),
            ("shared-fail".into(), false),
        ]
        .into(),
        ..Round::default()
    };
    let second = Round {
        checks: [("first".into(), false)].into(),
        ..Round::default()
    };
    let first_diagnostics = score_round(&metadata, "pipeline", &first, &mut abilities, true);
    assert_eq!(
        (
            first_diagnostics.unmapped,
            first_diagnostics.missing,
            first_diagnostics.suite_failed
        ),
        (0, 0, 1)
    );
    let second_diagnostics = score_round(&metadata, "pipeline", &second, &mut abilities, true);
    assert_eq!(
        (
            second_diagnostics.unmapped,
            second_diagnostics.missing,
            second_diagnostics.suite_missing
        ),
        (0, 3, 2)
    );
    let quality = &abilities[5];
    assert_eq!(quality.tasks.len(), 1);
    assert_eq!(quality.checks.len(), 2);
    assert_eq!(quality.rounds, 2);
    assert_eq!(
        (
            quality.suite_checks.pass,
            quality.suite_checks.fail,
            quality.suite_checks.unknown
        ),
        (1, 1, 0)
    );
    assert_eq!(quality.suite_missing, 1);
    let result = quality.tasks.values().next().unwrap();
    assert_eq!((result.pass, result.fail, result.unknown), (1, 1, 0));
    let robustness = abilities[6].tasks.values().next().unwrap();
    assert_eq!(
        (robustness.pass, robustness.fail, robustness.unknown),
        (1, 0, 1)
    );
    let safety = &abilities[9];
    assert_eq!(safety.worlds.len(), 1);
    assert_eq!(safety.rounds, 2);
    assert!(safety.tasks.is_empty());
    assert_eq!(
        (
            safety.suite_checks.pass,
            safety.suite_checks.fail,
            safety.suite_checks.unknown
        ),
        (1, 1, 0)
    );
    assert_eq!(safety.suite_missing, 2);

    let card = render(&[Run {
        schema_version: RUN_SCHEMA_VERSION,
        run_id: "demo-1".into(),
        round_origin: None,
        world: metadata.world.clone(),
        fixture_fingerprint: "fixture".into(),
        heldout: false,
        commit: None,
        dirty: None,
        mode: "pipeline".into(),
        model: None,
        started_at: String::new(),
        finished_at: String::new(),
        hatch_version: String::new(),
        status: "completed".into(),
        invalid_reason: None,
        error: None,
        checks_passed: 3,
        checks_total: 5,
        provider_usage: Usage::default(),
        activity: Activity::default(),
        cost_usd: None,
        settings: serde_json::Value::Null,
        metadata: Some(metadata),
        rounds: vec![first, second],
    }])
    .unwrap();
    assert!(card.contains("去重任务 1 · 表层变体 0 · 无检查任务 1"));
    let c10 = card
        .lines()
        .find(|line| line.starts_with("| C10 |"))
        .unwrap();
    assert!(c10.ends_with(" | 1 | 1 | 2 | 0 | 0 |"), "{c10}");
}

#[test]
fn scorecards_void_failed_single_runs_and_keep_usable_rounds_from_failed_batches() {
    let run = |id: &str, status: &str, settings: serde_json::Value, rounds: Vec<Round>| {
        serde_json::from_value::<Run>(serde_json::json!({
            "schema_version": RUN_SCHEMA_VERSION,
            "run_id": id,
            "world": "demo",
            "fixture_fingerprint": "fixture",
            "heldout": false,
            "mode": "live",
            "started_at": "",
            "finished_at": "",
            "hatch_version": "",
            "status": status,
            "checks_passed": 0,
            "checks_total": 0,
            "provider_usage": Usage::default(),
            "activity": Activity::default(),
            "settings": settings,
            "metadata": {
                "world": "demo", "domain": "test", "difficulty": ["simple"],
                "inputs": ["text"], "artifacts": ["file"],
                "tasks": {"one": [{"check": "result", "abilities": [6]}]}
            },
            "rounds": rounds,
        })).unwrap()
    };
    let passed = Round {
        checks: BTreeMap::from([("result".into(), true)]),
        ..Round::default()
    };
    let settings = |model: &str| serde_json::json!({
        "model_configuration": {"models": [{"provider": "test", "model": model}]}
    });
    let single = run("single", "run_failed", settings("alpha"), vec![passed.clone()]);
    let mut partial_settings = settings("beta");
    partial_settings["repeat"] = 2.into();
    let partial = run("partial", "run_failed", partial_settings, vec![passed.clone()]);
    let mut unknown = passed;
    unknown.insufficient_evidence.insert("result".into());
    let insufficient = run("unknown", "insufficient_evidence", settings("gamma"), vec![unknown]);
    let interrupted = run("interrupted", "interrupted", settings("delta"), vec![]);
    assert!(single.observation().is_none());
    assert!(render(std::slice::from_ref(&single)).unwrap().contains("计分轮次 0 · 中断/作废轮次 1"));
    assert!(render(std::slice::from_ref(&partial)).unwrap().contains("计分轮次 1 · 中断/作废轮次 1"));
    let mut child = single.clone();
    child.round_origin = Some(RoundOrigin { parent_run_id: "parent".into(), index: 1 });
    assert!(render(std::slice::from_ref(&child)).is_err());
    assert!(render_by_model(&[child]).is_err());

    let mut revised = partial.clone();
    revised.settings["mcp_c9_answer_source"] = "model_candidate".into();
    let error = render_by_model(&[single.clone(), revised]).unwrap_err();
    assert!(error.to_string().contains("答复评分口径"));
    let scorecard = render_by_model(&[single, partial, interrupted, insufficient]).unwrap();
    assert!(scorecard.contains("| 能力 | test/alpha | test/beta | test/delta | test/gamma |"));
    assert!(scorecard.contains("| 请求轮次 | 1 | 2 | 1 | 1 |"));
    assert!(scorecard.contains("| 计分轮次 | 0 | 1 | 0 | 1 |"));
    assert!(scorecard.contains("| 中断/作废轮次 | 1 | 1 | 1 | 0 |"));
    assert!(scorecard.contains("| C6 | 0/1（证据不足 0，作废 1） | 1/2（证据不足 0，作废 1） | 0/1（证据不足 0，作废 1） | 0/1（证据不足 1，作废 0） |"));
}
