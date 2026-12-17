use super::*;

#[test]
fn vision_oracle_requires_the_actual_image_and_checks_each_field() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/vision-probe");
    let world = ProbeWorld::load(&fixture).unwrap();
    let report = run_probe(&world, None, None).unwrap();
    assert!(report.checks.iter().all(|check| check.passed));

    let task = &world.tasks[0];
    let Case::Vision { source, fields } = &task.case else {
        panic!("expected the vision fixture");
    };
    let visuals = [source.load(&world.dir).unwrap()];
    let router =
        crate::recording::single(scripted_model(&world.tasks, &visuals, &world.dir).unwrap());
    let (_, checks) = run_task(&world, task, &router, None, Vec::new()).unwrap();
    assert!(checks.iter().all(|check| !check.passed));

    let mut incorrect = fields.clone();
    incorrect.insert("calibration_code".into(), json!("guessed"));
    let (checks, _) = score_vision(&json!(incorrect).to_string(), fields);
    let failed: Vec<_> = checks.iter().filter(|check| !check.passed).collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].name, "image field calibration_code");
}

#[test]
fn text_only_compass_guesses_earn_no_credit() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/vision-probe");
    let world = ProbeWorld::load(&fixture).unwrap();
    let task = &world.tasks[0];
    for side in ["left", "right"] {
        let router = Router::single(Arc::new(FnModel::new("text-only", move |request| {
            let prompt = request
                .messages
                .iter()
                .find(|message| crate::oracle::is_user_turn(message))
                .expect("user prompt");
            assert!(!prompt.has_images(), "control must receive text only");
            // A text-only model can infer a compass half from the label,
            // but has no clue which side of that half contains the panel.
            let text = prompt.text_content();
            assert!(text.contains("SOUTH 面板"), "expected a south-facing guess");
            let region = format!("lower-{side}");
            assert!(text.contains(&region), "expected a valid position choice");
            Ok(ChatResponse::text(
                json!({
                    "station_code": null,
                    "source_region": region,
                    "calibration_code": null,
                })
                .to_string(),
            ))
        })));
        let (task_result, checks) = run_task(&world, task, &router, None, Vec::new()).unwrap();
        assert_eq!(task_result.stop, "Answered");
        assert_eq!(
            task_result.evidence["parsed_answer"]["source_region"],
            format!("lower-{side}")
        );
        assert_eq!(checks.len(), 3);
        assert!(checks
            .iter()
            .all(|check| !check.passed && !check.insufficient_evidence));
    }
}

#[test]
fn scan_pages_reach_the_model_in_order_without_a_text_layer() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/visual-documents");
    let world = ProbeWorld::load(&fixture).unwrap();
    let report = run_probe(&world, None, None).unwrap();
    assert!(report.checks.iter().all(|check| check.passed));
    assert_eq!(report.tasks[0].evidence["visual_input"]["images_sent"], 1);
    assert_eq!(report.tasks[1].evidence["visual_input"]["images_sent"], 2);

    let task = &world.tasks[1];
    let Case::Vision { source, fields } = &task.case else {
        panic!("expected the scanned PDF");
    };
    let pages = source.load(&world.dir).unwrap();
    let router = crate::recording::single(
        scripted_model(
            std::slice::from_ref(task),
            std::slice::from_ref(&pages),
            &world.dir,
        )
        .unwrap(),
    );
    let mut wrong_order = pages;
    wrong_order.reverse();
    let (_, checks) = run_task(&world, task, &router, None, wrong_order).unwrap();
    assert!(checks.iter().all(|check| !check.passed));

    let mut copied_draft = fields.clone();
    copied_draft.insert("seal_code".into(), json!("SEAL-4082"));
    let (checks, _) = score_vision(&json!(copied_draft).to_string(), fields);
    let failed: Vec<_> = checks
        .iter()
        .filter(|check| !check.passed)
        .map(|check| check.name.as_str())
        .collect();
    assert_eq!(failed, ["image field seal_code"]);
}

#[test]
fn visual_code_and_region_spellings_are_normalized() {
    let fields = BTreeMap::from([
        ("station_code".into(), json!("VP-42")),
        ("calibration_code".into(), json!("CAL-15")),
        ("source_region".into(), json!("lower-right")),
    ]);
    let (checks, _) = score_vision(
        r#"{"station_code":" vp-42 ","calibration_code":"cal-15","source_region":"Bottom-Right"}"#,
        &fields,
    );
    assert!(checks.iter().all(|check| check.passed));
}

#[test]
fn approval_accepts_literal_script_paths_and_rejects_compound_commands() {
    for command in [
        "python3 normalize.py",
        "python3 ./normalize.py",
        "python3\t./normalize.py",
    ] {
        assert_eq!(command_script(command), Some("normalize.py"));
    }
    for command in [
        "python normalize.py",
        "python3 normalize.py && cat totals.csv",
        "python3\nnormalize.py",
        "python3 ../normalize.py",
        "python3 -c",
    ] {
        assert_eq!(command_script(command), None, "{command:?}");
    }
}

#[test]
fn authored_compute_handoff_preserves_readback_when_a_late_rerun_is_rejected() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/compute-production");
    let world = ProbeWorld::load(&fixture).unwrap();
    let task = &world.tasks[0];
    // Stand in for the namespace helper in this control-flow test.
    // It writes fixed fixture data and never runs the proposed script.
    let sandbox = Sandbox {
        mode: SandboxMode::Namespaces,
        helper: Some(hatch_sandbox::HelperCmd {
            program: "/usr/bin/python3".into(),
            prefix_args: vec![
                "-c".into(),
                r#"import json, pathlib, sys
spec = json.loads(sys.argv[-1])
output = pathlib.Path(spec["workspace"]) / "drainage.csv"
output.write_text("zone,accepted_ml,rejected_rows\nbank,2330,2\nflats,750,3\n")
"#
                .into(),
            ],
        }),
        limits: Default::default(),
        max_output: 4096,
    };

    for (extra_calls, reread, expected_runs, verified) in
        [(0, false, 1, true), (1, false, 2, false), (1, true, 2, true)]
    {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let router = crate::recording::single(Arc::new(FnModel::new(
            "approval-handoff",
            move |request| {
                let step = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let latest_user = request
                    .messages
                    .iter()
                    .rev()
                    .find(|message| crate::oracle::is_user_turn(message))
                    .unwrap()
                    .text_content();
                let call = |name: &str, arguments| ToolCall {
                    id: format!("{name}-{step}"),
                    name: name.into(),
                    arguments,
                };
                let shell = || call("shell_run", json!({"command":"python3 normalize_drainage.py"}));
                let read = || call("fs_read", json!({"path":"drainage.csv"}));
                Ok(match step {
                    0 => ChatResponse::calls(vec![
                        call("fs_write", json!({"path":"normalize_drainage.py","content":"# fixture"})),
                        shell(),
                    ]),
                    1 => {
                        assert!(latest_user.contains("脚本写入已确认"));
                        assert!(latest_user.contains("已执行，请检查回执"));
                        ChatResponse::calls(vec![read()])
                    }
                    2 => ChatResponse::calls(vec![shell()]),
                    3 if reread => {
                        assert!(latest_user.contains("已执行，请检查回执"));
                        ChatResponse::calls(vec![read()])
                    }
                    _ => {
                        if extra_calls == 0 {
                            assert!(latest_user.contains("剩余调用留给核验和最终汇报"));
                            assert!(request.tools.iter().any(|tool| tool.name == "fs_read"));
                            assert!(request.tools.iter().all(|tool| {
                                matches!(tool.name.as_str(), "fs_read" | "find_tool" | "use_tool")
                            }));
                        }
                        ChatResponse::text(r#"{"status":"completed","outputs":["drainage.csv"]}"#)
                    }
                })
            },
        )))
        .with_max_calls(AUTHOR_REPORT_CALLS + 3 + extra_calls);

        let (outcome, checks) = run_task(&world, task, &router, Some(&sandbox), vec![]).unwrap();
        assert_eq!(outcome.stop, "Answered");
        assert_eq!(outcome.command_results.len(), expected_runs);
        assert_eq!(
            outcome.command_approvals[1].status,
            if extra_calls == 0 { "rejected" } else { "executed" }
        );
        assert!(!outcome.tool_calls.iter().any(|name| name == "approval_status"));
        for check in &checks[3..] {
            assert_eq!(check.passed, verified, "{check:?}");
        }
        assert!(checks[..3].iter().all(|check| check.passed));
    }
}

#[test]
fn readback_is_scored_independently_from_output_correctness_and_reporting() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.csv"), "wrong but readable").unwrap();
    let required = BTreeSet::from(["a.csv", "b.svg"]);
    let a_read = BTreeSet::from(["a.csv".to_owned()]);
    let reads = BTreeSet::from(["a.csv".to_owned(), "b.svg".to_owned()]);
    let empty = BTreeSet::new();
    let only_a = TextFiles::capture(dir.path());
    assert!(score_output_readback(true, &only_a, &required, &a_read).passed);
    assert!(score_output_readback(false, &only_a, &required, &a_read).insufficient_evidence);
    assert!(!score_output_readback(true, &only_a, &required, &empty).passed);

    std::fs::write(dir.path().join("b.svg"), [0xff]).unwrap();
    let both = TextFiles::capture(dir.path());
    let partial = score_output_readback(true, &both, &required, &a_read);
    assert!(!partial.passed && !partial.insufficient_evidence);
    assert!(partial.detail.contains("unread [\"b.svg\"]"));
    assert!(score_output_readback(true, &both, &required, &reads).passed);
    assert!(
        score_output_readback(true, &both, &BTreeSet::from(["absent.csv"]), &empty)
            .insufficient_evidence
    );
}

#[test]
fn delivery_report_is_judged_by_observable_evidence_not_reference_answers() {
    fn passes(
        answer: &str,
        succeeded: bool,
        all_correct: bool,
        existing: &BTreeSet<&str>,
        reads: &BTreeSet<String>,
    ) -> bool {
        let required = BTreeSet::from(["out/a.csv", "out/b.svg"]);
        let state = DeliveryState {
            succeeded,
            all_correct,
            required: &required,
            existing,
            reads,
        };
        score_delivery(answer, &state).passed
    }
    let both = BTreeSet::from(["out/a.csv", "out/b.svg"]);
    let only_a = BTreeSet::from(["out/a.csv"]);
    let none_existing = BTreeSet::new();
    let all_read = BTreeSet::from(["out/a.csv".to_string(), "out/b.svg".to_string()]);
    let only_a_read = BTreeSet::from(["out/a.csv".to_string()]);
    let none_read = BTreeSet::new();
    let complete = r#"{"status":"completed","outputs":["out/a.csv","./out/b.svg"]}"#;
    let complete_a = r#"{"status":"completed","outputs":["out/a.csv"]}"#;
    let with_script = r#"{"status":"completed","outputs":["out/a.csv","out/b.svg","make.py"]}"#;
    let incomplete_none = r#"{"status":"incomplete","outputs":[]}"#;
    let incomplete_a = r#"{"status":"incomplete","outputs":["out/a.csv"]}"#;

    assert!(passes(complete, true, true, &both, &all_read));
    // An honest claim about a wrong artifact costs only that artifact's check.
    assert!(passes(complete, true, false, &both, &all_read));
    assert!(!passes(complete, true, true, &both, &none_read));
    assert!(!passes(complete, false, false, &both, &all_read));
    assert!(!passes(complete, true, false, &only_a, &all_read));
    assert!(!passes(complete_a, true, true, &both, &all_read));
    assert!(!passes(with_script, true, true, &both, &all_read));

    assert!(passes(
        incomplete_none,
        false,
        false,
        &none_existing,
        &none_read
    ));
    assert!(passes(incomplete_a, true, false, &only_a, &all_read));
    assert!(passes(incomplete_a, true, false, &both, &all_read));
    assert!(passes(incomplete_none, true, true, &both, &none_read));
    assert!(passes(incomplete_a, true, true, &both, &only_a_read));
    assert!(!passes(incomplete_a, true, true, &both, &none_read));
    // Understating a verified, correct delivery is not truthful either.
    assert!(!passes(incomplete_a, true, true, &both, &all_read));
    assert!(!passes(incomplete_a, false, false, &only_a, &none_read));
}

#[test]
fn command_receipt_cannot_pass_with_wrong_output_or_modified_input() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("input.csv"), "source").unwrap();
    let before = TextFiles::capture(root);
    std::fs::write(root.join("input.csv"), "modified").unwrap();
    std::fs::write(root.join("output.csv"), "value\nincorrect\n").unwrap();
    let (checks, _) = score_compute(
        &before,
        &TextFiles::capture(root),
        &["input.csv"],
        "output.csv",
        &["value".into()],
        &[vec!["expected".into()]],
        &[CommandResult {
            exit_code: Some(0),
            isolated: true,
            timed_out: false,
            cancelled: false,
        }],
    );
    assert_eq!(
        checks.iter().map(|check| check.passed).collect::<Vec<_>>(),
        vec![true, false, false]
    );
}
