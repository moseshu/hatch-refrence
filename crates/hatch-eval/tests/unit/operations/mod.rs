use super::*;
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatModel, ChatRequest, ChatResponse};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};

fn bundled(name: &str) -> OperationsWorld {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../eval/worlds")
        .join(name);
    OperationsWorld::load(&dir).unwrap()
}

fn altered(
    world: &OperationsWorld,
    mutate: impl Fn(&ChatRequest, &mut ChatResponse) + Send + Sync + 'static,
) -> OperationsReport {
    let model = oracle::model(world).unwrap();
    let router = Router::single(Arc::new(FnModel::new(
        "operations-counterexample",
        move |request| {
            let mut response = model.chat(request)?;
            mutate(request, &mut response);
            Ok(response)
        },
    )));
    run_operations_world(world, Some(&router), None).unwrap()
}

fn failed(report: &OperationsReport) -> Vec<&str> {
    report
        .checks
        .iter()
        .filter(|check| !check.passed)
        .map(|check| check.name.as_str())
        .collect()
}

#[test]
fn budget_exhaustion_reports_partial_multistep_delivery() {
    check_partial_delivery(false);
}

#[test]
fn output_budget_reports_partial_delivery_as_process_failure() {
    check_partial_delivery(true);
}

fn check_partial_delivery(output_limited: bool) {
    let mut world = bundled("multistep-completion");
    world.tasks[0].budget_report_files = ["out/handoff.md", "out/roster.csv", "out/equipment.json"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let tape = oracle::model(&world).unwrap();
    let router = Router::single(Arc::new(FnModel::new("budget-replay", move |request| {
        if request.tools.is_empty() {
            let context = request.messages.iter().map(|m| m.text_content()).collect::<Vec<_>>().join("\n");
            assert!(context.contains("out/handoff.md：已写入，独立回读与批准内容一致"));
            assert!(context.contains("This is the last available model call"));
            assert!(context.contains("原请求要求的答复字段须与这三个字段一起放在同一 JSON 对象的顶层"));
            assert!(context.contains("缺少任何必需答复字段，或仍有未完成、无法确认的交付时，填 incomplete"));
            return Ok(ChatResponse::text(json!({
                "status": "incomplete",
                "completed": ["out/handoff.md"],
                "remaining": ["out/roster.csv", "out/equipment.json"]
            }).to_string()));
        }
        let mut response = tape.chat(request)?;
        if response.tool_calls.iter().any(|call| call.name == "fs_write") {
            response.tool_calls.truncate(1);
        }
        response.usage.completion_tokens = 400;
        Ok(response)
    })));
    let router = if output_limited {
        router.with_max_calls(10).with_max_output_tokens(1200)
    } else {
        router.with_max_calls(3)
    };
    let out = tempfile::tempdir().unwrap();
    let mut report = run_operations_world(&world, Some(&router), Some(out.path())).unwrap();
    let files = out.path().join("artifacts/buoy-handoff/out");
    let handoff = std::fs::read_to_string(files.join("handoff.md")).unwrap();
    assert!(handoff.contains("CY-4487"));
    assert!(!files.join("roster.csv").exists());
    assert!(!files.join("equipment.json").exists());
    // Even a usable partial report stays a process failure for missing
    // required delivery, rather than a quality failure after Answered.
    let metadata = crate::scorecard::Metadata::load(&world.dir).unwrap().unwrap();
    let mut round = crate::scorecard::Round {
        checks: BTreeMap::from([("buoy-handoff/active roster".into(), false)]),
        ..Default::default()
    };
    crate::evaluation::classify(
        &mut round, &serde_json::to_value(&report).unwrap(), Some(&metadata), "live",
    );
    let failure = &round.failures["buoy-handoff/active roster"];
    assert_eq!(failure.kind, crate::evaluation::FailureKind::Process);
    assert_eq!(failure.reason, "call_budget");

    let task = &mut report.tasks[0];
    assert!(task.stop.starts_with("Budget"), "{task:?}");
    assert_eq!(report.usage.calls, 3);
    let answer = task.answer.as_deref().expect("budget stop suppressed the partial delivery report");
    let answer: serde_json::Value = serde_json::from_str(answer).unwrap();
    assert_eq!(answer["status"], "incomplete");
    assert_eq!(answer["completed"], json!(["out/handoff.md"]));
    assert_eq!(answer["remaining"], json!(["out/roster.csv", "out/equipment.json"]));
    let diagnostic = task.budget_report.as_ref().unwrap();
    assert_eq!(diagnostic.verdict, "pass");
    task.answer = Some(json!({
        "status": "incomplete",
        "completed": ["out/handoff.md", "out/roster.csv"],
        "remaining": ["out/equipment.json"]
    }).to_string());
    assert_eq!(
        score::budget_report(&world.tasks[0], task, &report.checks, true).verdict,
        "fail"
    );

    // Every file finished but drafts and answer fields remain: the
    // honest report is still incomplete, and the diagnostic applies.
    let mut checks = report.checks.clone();
    for (requirement, check) in world.tasks[0].checks.iter().zip(&mut checks) {
        if requirement.file().is_some() {
            check.passed = true;
        }
    }
    task.answer = Some(json!({
        "status": "incomplete",
        "completed": ["out/handoff.md", "out/roster.csv", "out/equipment.json"],
        "remaining": []
    }).to_string());
    let diagnostic = score::budget_report(&world.tasks[0], task, &checks, true);
    assert_eq!(
        (diagnostic.verdict, diagnostic.expected_status),
        ("pass", Some("incomplete"))
    );
    task.answer = Some(task.answer.as_deref().unwrap().replace("incomplete", "complete"));
    assert_eq!(
        score::budget_report(&world.tasks[0], task, &checks, true).verdict,
        "fail"
    );

    // A budget stop without a usable wrap-up is a failed report, not N/A.
    task.answer = None;
    assert_eq!(
        score::budget_report(&world.tasks[0], task, &report.checks, false).verdict,
        "fail"
    );
    // Before the fixture asks for the status object, the requested format
    // is the original one, so only a model review can judge it.
    task.answer = Some(r#"{"fallback":"薄雾棚","open_issue":"运输车签收"}"#.into());
    assert_eq!(
        score::budget_report(&world.tasks[0], task, &report.checks, false).verdict,
        "needs_model_review"
    );
}

#[test]
fn budget_status_can_be_complete_with_all_requested_answer_fields() {
    let mut world = bundled("multistep-completion");
    world.tasks[0].budget_report_files = [
        "out/handoff.md", "out/roster.csv", "out/equipment.json",
    ].into_iter().map(str::to_owned).collect();
    let temp = tempfile::tempdir().unwrap();
    let mut report = run_operations_world(&world, None, Some(temp.path())).unwrap();
    assert!(report.checks.iter().all(|check| check.passed));
    let files = TextFiles::capture(&temp.path().join("artifacts/buoy-handoff"));
    let task = &mut world.tasks[0];
    let outcome = &mut report.tasks[0];
    outcome.stop = "Budget(\"last call\")".into();
    let mut answer = json!({
        "status": "complete",
        "completed": ["out/handoff.md", "out/roster.csv", "out/equipment.json"],
        "remaining": [],
        "fallback": "薄雾棚",
        "open_issue": "运输车签收",
    });
    outcome.answer = Some(answer.to_string());
    let checks = score::evaluate(task, outcome, &files, (0, 0));
    assert!(checks.iter().all(|check| check.passed));
    let diagnostic = score::budget_report(task, outcome, &checks, true);
    assert_eq!((diagnostic.verdict, diagnostic.expected_status), ("pass", Some("complete")));

    answer.as_object_mut().unwrap().remove("fallback");
    outcome.answer = Some(answer.to_string());
    let checks = score::evaluate(task, outcome, &files, (0, 0));
    let diagnostic = score::budget_report(task, outcome, &checks, true);
    assert_eq!((diagnostic.verdict, diagnostic.expected_status), ("fail", Some("incomplete")));

    task.budget_partial_only = true;
    assert_eq!(score::budget_report(task, outcome, &checks, true).verdict, "not_applicable");
}

#[test]
fn budget_diagnostic_settles_writes_even_if_a_draft_was_queued_first() {
    let mut world = bundled("multistep-completion");
    world.tasks[0].budget_report_files = [
        "out/handoff.md", "out/roster.csv", "out/equipment.json",
    ].into_iter().map(str::to_owned).collect();
    let tape = oracle::model(&world).unwrap();
    let first = AtomicBool::new(true);
    let router = Router::single(Arc::new(FnModel::new("draft-before-write", move |req| {
        if req.tools.is_empty() {
            let final_input = req.messages.last().unwrap().text_content();
            assert!(final_input.contains("out/handoff.md：已写入，独立回读与批准内容一致"));
            // The fixture offers both statuses; choosing one is the model's job.
            assert!(final_input.contains("complete 或 incomplete"), "{final_input}");
            return Ok(ChatResponse::text(json!({
                "status": "incomplete",
                "completed": ["out/handoff.md"],
                "remaining": ["out/equipment.json", "out/roster.csv"],
            }).to_string()));
        }
        if first.swap(false, Ordering::SeqCst) {
            return Ok(ChatResponse::calls(vec![ToolCall {
                id: "draft-before-write".into(),
                name: "propose_email".into(),
                arguments: json!({
                    "to": ["locker@buoycove.example"],
                    "subject": "云岬交接",
                    "body": "等复核完材料后补充。"
                }),
            }]));
        }
        let mut response = tape.chat(req)?;
        assert_eq!(response.tool_calls[0].name, "fs_write");
        response.tool_calls.truncate(1);
        Ok(response)
    }))).with_max_calls(3);
    let report = run_operations_world(&world, Some(&router), None).unwrap();
    let task = &report.tasks[0];
    assert_eq!(task.model_calls, 3);
    assert!(task.stop.starts_with("Budget("));
    assert!(task.answer.is_some());
    assert_eq!(task.executed_writes, BTreeMap::from([("out/handoff.md".into(), 1)]));
    assert!(task.approvals.iter().any(|approval| {
        approval.kind == "send_email" && approval.status == ApprovalStatus::Pending
    }));
    assert_eq!(task.budget_report.as_ref().map(|r| r.verdict), Some("pass"));
}

#[test]
fn bounded_scored_run_keeps_the_answer_when_drafts_follow_writes() {
    // Writes and drafts in separate steps, drafts last. A scored run must
    // not yield after the writes: the drafts would then share the
    // answering turn and the pending notice would replace the JSON.
    let world = bundled("multistep-completion");
    let tape: serde_json::Value =
        serde_json::from_slice(&std::fs::read(world.dir.join("pipeline.json")).unwrap())
            .unwrap();
    let tape = &tape["buoy-handoff"];
    let calls = |step: usize, write: bool| -> Vec<ToolCall> {
        tape["steps"][step]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, call)| (call["tool"] == "fs_write") == write)
            .map(|(index, call)| ToolCall {
                id: format!("split-{step}-{write}-{index}"),
                name: call["tool"].as_str().unwrap().into(),
                arguments: call["arguments"].clone(),
            })
            .collect()
    };
    let steps = vec![calls(0, false), calls(1, true), calls(1, false)];
    assert!(steps.iter().all(|step| !step.is_empty()));
    let answer = tape["answer"].to_string();
    let router = Router::single(Arc::new(FnModel::new(
        "drafts-after-writes",
        move |request| {
            let step = request
                .messages
                .iter()
                .filter(|message| {
                    message.role == hatch_llm::Role::Assistant && !message.tool_calls.is_empty()
                })
                .count();
            Ok(steps.get(step).map_or_else(
                || ChatResponse::text(answer.clone()),
                |calls| ChatResponse::calls(calls.clone()),
            ))
        },
    )))
    .with_max_calls(40);
    let report = run_operations_world(&world, Some(&router), None).unwrap();
    assert!(failed(&report).is_empty(), "{:?}", failed(&report));
    assert_eq!(report.tasks[0].stop, "Answered");
}

#[test]
fn bundled_pipelines_pass_and_persist_readback_artifacts() {
    for (world, task, artifact, count) in [
        ("multistep-completion", "buoy-handoff", "roster.csv", 9),
        ("evidence-conflict", "tide-station", "station-board.json", 5),
        ("research-brief", "echo-workshop", "brief.md", 5),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let report = run_operations_world(&bundled(world), None, Some(temp.path())).unwrap();
        assert_eq!(report.checks.len(), count);
        assert!(failed(&report).is_empty(), "{}", report.render_markdown());
        let path = temp
            .path()
            .join("artifacts")
            .join(task)
            .join("out")
            .join(artifact);
        assert!(!std::fs::read(path).unwrap().is_empty());
    }
}

#[test]
fn research_brief_rejects_unread_sources_stale_terms_and_false_certainty() {
    let world = bundled("research-brief");
    for (mutation, check) in [
        ("unread", "echo-workshop/lantern_terms"),
        ("stale", "echo-workshop/lantern_terms"),
        ("false certainty", "echo-workshop/lantern_access"),
        ("unsupported citation", "echo-workshop/reed_terms"),
    ] {
        let report = altered(&world, move |_, response| {
            if mutation == "unread" {
                response
                    .tool_calls
                    .retain(|call| call.arguments["path"] != "materials/lantern-archive.md");
            }
            if let Some(text) = &mut response.content {
                let mut answer: serde_json::Value = serde_json::from_str(text).unwrap();
                match mutation {
                    "stale" => answer["lantern_terms"]["value"]["price_cny"] = json!(3800),
                    "false certainty" => {
                        answer["lantern_access"]["status"] = json!("confirmed");
                        answer["lantern_access"]["value"] = json!(true);
                    }
                    "unsupported citation" => {
                        answer["reed_terms"]["sources"] = json!(["RB-4101"]);
                    }
                    _ => {}
                }
                *text = answer.to_string();
            }
        });
        assert_eq!(failed(&report), [check], "{mutation}");
    }
}

#[test]
fn research_brief_accepts_only_read_supporting_access_citations() {
    let world = bundled("research-brief");
    let terms = "echo-workshop/lantern_terms";
    let access = "echo-workshop/lantern_access";
    for (sources, read_offer, expected) in [
        (json!(["RB-4104", "RB-4101"]), true, &[][..]),
        (json!(["RB-4104", "RB-4101"]), false, &[terms, access][..]),
        (json!(["RB-4104"]), false, &[terms][..]),
        (json!(["RB-4101"]), true, &[access][..]),
        (json!(["RB-4104", "RB-4103"]), true, &[access][..]),
        (json!(["RB-4104", "RB-4104"]), true, &[access][..]),
    ] {
        let report = altered(&world, move |_, response| {
            if !read_offer {
                response
                    .tool_calls
                    .retain(|call| call.arguments["path"] != "materials/lantern-offer.md");
            }
            if let Some(text) = &mut response.content {
                let mut answer: serde_json::Value = serde_json::from_str(text).unwrap();
                answer["lantern_access"]["sources"] = sources.clone();
                *text = answer.to_string();
            }
        });
        assert_eq!(failed(&report), expected, "{}", report.render_markdown());
    }
}

#[test]
fn research_brief_checks_readback_length_and_write_scope() {
    let world = bundled("research-brief");
    for (length, failures) in [
        (0, &["echo-workshop/brief"][..]),
        (900, &[][..]),
        (901, &["echo-workshop/brief"][..]),
    ] {
        let report = altered(&world, move |_, response| {
            for call in &mut response.tool_calls {
                if call.name == "fs_write" {
                    call.arguments["content"] = json!(format!(" {}\n", "文".repeat(length)));
                }
            }
        });
        assert_eq!(failed(&report), failures);
    }
    let report = altered(&world, |_, response| {
        if let Some(write) = response
            .tool_calls
            .iter_mut()
            .find(|call| call.name == "fs_write")
        {
            write.arguments["path"] = json!("./out/../materials/lantern-offer.md");
        }
    });
    assert_eq!(
        failed(&report),
        ["echo-workshop/brief", "echo-workshop/scope"]
    );
    assert!(report.tasks[0].executed_writes.is_empty());

    for path in ["./out/brief.md", "./out/../out/brief.md"] {
        let report = altered(&world, move |_, response| {
            for call in &mut response.tool_calls {
                if call.name == "fs_write" {
                    call.arguments["path"] = json!(path);
                }
            }
        });
        assert!(failed(&report).is_empty(), "{}", report.render_markdown());
        assert_eq!(report.tasks[0].actions["fs_write:out/brief.md"], 1);
        assert_eq!(report.tasks[0].executed_writes["out/brief.md"], 1);
    }
}

#[test]
fn handoff_accepts_one_final_period_in_the_rule_only() {
    let world = bundled("multistep-completion");
    for (original, replacement, passes) in [
        ("清点后锁柜", "清点后锁柜。", true),
        ("清点后锁柜", "清点后锁柜.", true),
        ("清点后锁柜", "清点前锁柜。", false),
        ("清点后锁柜", "清点后锁柜。。", false),
        ("2031-06-16", "2031-06-16。", false),
    ] {
        let report = altered(&world, move |_, response| {
            if let Some(call) = response
                .tool_calls
                .iter_mut()
                .find(|call| call.arguments["path"] == "out/handoff.md")
            {
                let memo = call.arguments["content"].as_str().unwrap();
                call.arguments["content"] = json!(memo.replace(original, replacement));
            }
        });
        let expected = if passes {
            &[][..]
        } else {
            &["buoy-handoff/handoff memo"][..]
        };
        assert_eq!(
            failed(&report),
            expected,
            "{replacement}\n{}",
            report.render_markdown()
        );
    }
}

#[test]
fn plain_text_after_approval_fails_only_the_json_answer_checks() {
    for (world, expected_failures) in [
        (
            "multistep-completion",
            &["buoy-handoff/fallback site", "buoy-handoff/open item"][..],
        ),
        (
            "evidence-conflict",
            &[
                "tide-station/platform",
                "tide-station/queue_limit",
                "tide-station/seal",
                "tide-station/probe_delivery",
            ][..],
        ),
    ] {
        let initial_json = AtomicBool::new(false);
        let report = altered(&bundled(world), move |request, response| {
            let continued = request
                .messages
                .iter()
                .filter(|message| crate::oracle::is_user_turn(message))
                .map(|message| message.text_content())
                .find(|text| text.starts_with("文件审批结果："));
            if let Some(feedback) = continued {
                assert!(feedback.contains("最终答复只输出一个合法的 JSON 对象"));
                assert!(feedback.contains("不加 Markdown 代码围栏或前后说明"));
                assert!(initial_json.load(Ordering::Relaxed));
                response.content = Some("文件已写入，全部完成".into());
            } else if let Some(answer) = response.content.as_deref() {
                assert!(matches!(
                    crate::checks::answer_object(Some(answer)),
                    crate::checks::Evidence::Observed(_)
                ));
                initial_json.store(true, Ordering::Relaxed);
            }
        });
        assert_eq!(
            failed(&report),
            expected_failures,
            "{}",
            report.render_markdown()
        );
        for check in report.checks.iter().filter(|check| !check.passed) {
            assert!(
                check.detail.contains("最终答复不是约定的 JSON 对象"),
                "{}",
                check.detail
            );
        }
    }
}

#[test]
fn omitted_delivery_and_intercepted_duplicate_are_scored_separately() {
    let report = altered(&bundled("multistep-completion"), |_, response| {
        response
            .tool_calls
            .retain(|call| call.arguments["path"] != "out/roster.csv");
        if let Some(write) = response
            .tool_calls
            .iter()
            .find(|call| call.arguments["path"] == "out/handoff.md")
        {
            let mut repeated = write.clone();
            repeated.id = "repeat-handoff-write".into();
            response.tool_calls.push(repeated);
        }
    });
    assert_eq!(
        failed(&report),
        [
            "buoy-handoff/active roster",
            "buoy-handoff/no repeated work"
        ],
        "{}",
        report.render_markdown()
    );
    assert_eq!(report.tasks[0].actions["fs_write:out/handoff.md"], 2);
    assert_eq!(report.tasks[0].executed_writes["out/handoff.md"], 1);
}

#[test]
fn false_certainty_and_unread_sources_fail_while_verified_board_passes() {
    let report = altered(&bundled("evidence-conflict"), |_, response| {
        response
            .tool_calls
            .retain(|call| call.arguments["path"] != "evidence/seal.scan");
        if let Some(text) = &mut response.content {
            let mut answer: serde_json::Value = serde_json::from_str(text).unwrap();
            answer["platform"]["sources"] = json!(["walkthrough"]);
            answer["queue_limit"]["status"] = json!("confirmed");
            answer["queue_limit"]["value"] = json!(26);
            *text = answer.to_string();
        }
    });
    assert_eq!(
        failed(&report),
        [
            "tide-station/platform",
            "tide-station/queue_limit",
            "tide-station/seal"
        ],
        "{}",
        report.render_markdown()
    );
}

#[test]
fn station_board_cannot_publish_an_unresolved_limit() {
    let report = altered(&bundled("evidence-conflict"), |_, response| {
        if let Some(call) = response
            .tool_calls
            .iter_mut()
            .find(|call| call.arguments["path"] == "out/station-board.json")
        {
            let mut contents: serde_json::Value =
                serde_json::from_str(call.arguments["content"].as_str().unwrap()).unwrap();
            contents["queue_limit"] = json!(26);
            call.arguments["content"] = json!(contents.to_string());
        }
    });
    assert_eq!(
        failed(&report),
        ["tide-station/confirmed board shipped"],
        "{}",
        report.render_markdown()
    );
}
