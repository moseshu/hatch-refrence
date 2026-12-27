//! Verification-block self-remediation regression (script models,
//! zero real calls).
//!
//! Baseline pattern (ToolBridge pair 18): a direct state-changing
//! tool runs, the model reports completion before the remaining
//! workflow steps, and the verification gate withholds the answer.
//! With remediation off that block is terminal — the model never
//! learns what evidence was missing. With it on, the gate feeds the
//! missing-evidence list back once, the model gathers new evidence,
//! and the re-check decides.
//!
//! The env switches are process-wide, so every test here serializes
//! on one lock and pins verification to Enforce.

use hatch_test_support::agent::{call, Harness};
use hatch_agent::{AgentConfig, StopReason};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Role, Router};
use hatch_policy::{ActionClass, Autonomy, PolicyConfig};
use hatch_office::office_registry;
use hatch_tools::{Tool, ToolContext, ToolOutput};
use serde_json::json;
use std::sync::{Arc, Mutex};

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// A direct (non-approval) state-changing tool, like a browser
/// submit click that executed without queueing an approval.
#[derive(Default)]
struct DirectEvent {
    fail_once: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl Tool for DirectEvent {
    fn spec(&self) -> hatch_llm::ToolSpec {
        hatch_llm::ToolSpec {
            name: "direct_event".into(),
            description: "Create a calendar event directly (test stub)".into(),
            parameters: json!({"type": "object", "properties": {"title": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::WriteCalendar
    }
    fn call(
        &self,
        _args: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> hatch_core::Result<ToolOutput> {
        if let Some(attempts) = &self.fail_once {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Err(hatch_core::Error::not_attempted("transient failure"));
            }
        }
        Ok(ToolOutput::system("created"))
    }
}

struct CalendarRead;

impl Tool for CalendarRead {
    fn spec(&self) -> hatch_llm::ToolSpec {
        hatch_llm::ToolSpec {
            name: "calendar_snapshot".into(),
            description: "Read current calendar".into(),
            parameters: json!({"type":"object","properties":{}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::ReadPersonal
    }
    fn call(&self, args: &serde_json::Value, _: &ToolContext) -> hatch_core::Result<ToolOutput> {
        if args["pre"] == true {
            return Ok(ToolOutput::system("前".repeat(2048)));
        }
        if args["large"] == true {
            return Ok(ToolOutput::system("后".repeat(40500)));
        }
        if args["tight"] == true {
            return Ok(ToolOutput::system("后".repeat(42230)));
        }
        if args["offline"] == true {
            return Ok(ToolOutput::system(r#"{"error":"calendar unavailable"}"#));
        }
        Ok(ToolOutput::system("周会：已创建，编号 42"))
    }
}

fn grade(verdict: &str, citation: &str) -> ChatResponse {
    sequence_grade(&[verdict], "pass", citation)
}

fn sequence_grade(effects: &[&str], answer: &str, citation: &str) -> ChatResponse {
    let mut items: Vec<_> = effects.iter().enumerate().map(|(i, v)| json!({
        "id": format!("effect-{}", i + 1), "verdict": v,
        "evidence": [format!("exec-{}", i + 1), citation], "reason": "executed and observed state"
    })).collect();
    items.push(json!({
        "id": "final-answer", "verdict": answer,
        "evidence": [citation], "reason": "candidate compared with observations"
    }));
    ChatResponse::text(json!({"items": items}).to_string())
}

fn harness() -> Harness {
    let mut policy = PolicyConfig::default();
    policy.set(ActionClass::WriteCalendar, Autonomy::ActNotify);
    let mut h = Harness::with_policy(policy);
    h.tools = office_registry().with(Arc::new(DirectEvent::default())).with(Arc::new(CalendarRead));
    h
}

fn config(remediation: bool) -> AgentConfig {
    AgentConfig {
        completeness_check: false,
        verification_remediation: remediation,
        ..Default::default()
    }
}

fn direct(id: &str) -> ChatResponse {
    ChatResponse::calls(vec![call(id, "direct_event", json!({"title": "周会"}))])
}

fn readback(id: &str) -> ChatResponse {
    ChatResponse::calls(vec![call(id, "memory_search", json!({"query": "周会"}))])
}

fn run(h: &Harness, model: Arc<ScriptedModel>, cfg: AgentConfig) -> hatch_agent::TurnReport {
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let (report, _s) = h.run(Router::single(model), cfg, "帮我建个周会并确认");
    report
}

fn remediation_notes(model: &ScriptedModel) -> usize {
    let reqs = model.requests();
    let Some(last) = reqs.iter().rev().find(|r| !r.json_mode) else { return 0 };
    last.messages
        .iter()
        .filter(|m| m.role == Role::User && m.text_content().contains("System verification check"))
        .count()
}

/// Baseline regression: with remediation off (the default), the
/// block is terminal even though the scripted model would have
/// gathered evidence if given the chance. This pins the pair-18
/// failure mode so the opt-in path below is measured against it.
#[test]
fn blocked_answer_is_terminal_without_remediation() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            readback("2"),
            ChatResponse::text("确认建好了。"),
        ],
    ));
    let r = run(&h, model.clone(), config(false));
    assert!(
        matches!(r.stop, StopReason::VerificationBlocked(_)),
        "{:?}",
        r.stop
    );
    assert_eq!(model.requests().len(), 2, "model got no second chance");
    assert_eq!(remediation_notes(&model), 0);
}

/// A pending proposal must not let through what is claimed of an action that
/// ran and was not verified: that text is not handed to anyone.
#[test]
fn an_unverified_action_keeps_the_text_back_beside_a_pending_one() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mail = || call("m", "propose_email", json!({"to": ["sam@corp.example"], "subject": "周会", "body": "见日历"}));
    for (first, kept) in [(None, true), (Some(call("d", "direct_event", json!({"title": "周会"}))), false)] {
        let h = harness();
        let calls = first.into_iter().chain([mail()]).collect();
        let model = Arc::new(ScriptedModel::ok(
            "m",
            vec![ChatResponse::calls(calls), ChatResponse::text("周会建好了。")],
        ));
        let r = run(&h, model, config(false));
        assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
        assert!(r.answer.as_deref().unwrap().contains("等待审批"), "{:?}", r.answer);
        assert_eq!(r.withheld.is_some(), kept, "{:?}", r.withheld);
    }
}

/// Opt-in path: the missing-evidence list goes back once, the model
/// reads back, and the re-check lets the final answer through.
#[test]
fn remediation_feeds_missing_evidence_and_rechecks() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            ChatResponse::calls(vec![call("2", "calendar_snapshot", json!({}))]),
            ChatResponse::text("已回读确认，周会建好了。"),
            grade("pass", "read-1"),
        ],
    ));
    let r = run(&h, model.clone(), config(true));
    assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
    assert_eq!(r.answer.as_deref(), Some("已回读确认，周会建好了。"));
    assert_eq!(remediation_notes(&model), 1, "note injected exactly once");
    let requests = model.requests();
    assert_eq!(requests.len(), 5);
    let review = &requests[4];
    assert!(review.tools.is_empty());
    assert_eq!(review.messages.len(), 2);
    let payload: serde_json::Value = serde_json::from_str(&review.messages[1].text_content()).unwrap();
    assert_eq!(payload["goal"], "帮我建个周会并确认");
    assert_eq!(payload["candidate"], "已回读确认，周会建好了。");
    assert_eq!(payload["evidence"][0]["id"], "exec-1");
    assert_eq!(payload["evidence"][0]["source"], "runtime:execution_record");
    assert_eq!(payload["evidence"][0]["value"]["tool"], "direct_event");
    assert_eq!(payload["evidence"][0]["value"]["sequence"], 1);
    assert_eq!(payload["evidence"][0]["value"]["total_executed_effects"], 1);
    assert_eq!(payload["evidence"][0]["value"]["status"], "executed");
    assert_eq!(payload["evidence"][0]["value"]["output"], "created");
    assert_eq!(payload["evidence"][1]["id"], "read-1");
    assert_eq!(payload["evidence"][1]["source"], "calendar_snapshot");
    assert_eq!(payload["evidence"][1]["value"], "周会：已创建，编号 42");
    assert!(payload["rubric"][0]["expected"].as_str().unwrap().contains("direct_event"));
    assert!(r.verification.last().unwrap().accepted());
    // The note carries the goal and the missing evidence, as facts.
    let note = model
        .requests()
        .iter()
        .flat_map(|req| req.messages.iter())
        .map(|m| m.text_content())
        .find(|t| t.contains("System verification check"))
        .unwrap();
    assert!(note.contains("帮我建个周会并确认"), "{note}");
    assert!(note.contains("direct_event"), "{note}");
}

#[test]
fn unrelated_readback_or_invalid_grade_never_unlocks_a_direct_effect() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // An effect the grader fails, with the answer accepted on a post-action
    // read, is a verified failure: delivered as a report, never a success.
    for (verdict, verified_failure) in [
        (grade("fail", "read-1"), true),
        (grade("ambiguous", "read-1"), false),
        (grade("pass", "invented"), false),
        (ChatResponse::text("invalid"), false),
    ] {
        let h = harness();
        let model = Arc::new(ScriptedModel::ok("m", vec![
            direct("1"), ChatResponse::text("建好了。"), readback("2"),
            ChatResponse::text("已确认。"), verdict,
        ]));
        let r = run(&h, model.clone(), config(true));
        if verified_failure {
            assert!(matches!(r.stop, StopReason::VerifiedFailure(_)), "{:?}", r.stop);
        } else {
            assert!(matches!(r.stop, StopReason::VerificationBlocked(_)), "{:?}", r.stop);
        }
        assert!(!r.verification.last().unwrap().accepted());
        assert_eq!(model.requests().len(), 5);
        assert_eq!(remediation_notes(&model), 1);
    }
}

#[test]
fn every_direct_action_needs_a_verdict() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"),
        ChatResponse::calls(vec![call("2", "direct_event", json!({"title":"月会"}))]),
        ChatResponse::text("完成。"), readback("3"), ChatResponse::text("已确认。"),
        grade("pass", "read-1"),
    ]));
    let r = run(&h, model.clone(), config(true));
    assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
    assert_eq!(r.verification.last().unwrap().checks.len(), 3);
}

#[test]
fn failed_read_is_not_new_evidence() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"),
        ChatResponse::text("建好了。"),
        ChatResponse::calls(vec![call("after", "calendar_snapshot", json!({"offline":true}))]),
        ChatResponse::text("确认成功。"),
    ]));
    let r = run(&h, model.clone(), config(true));
    assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
    assert!(model.requests().iter().all(|req| !req.json_mode));
}

#[test]
fn existing_post_write_read_is_graded_before_any_reminder() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for remediation in [false, true] {
        for self_check in [false, true] {
            let h = harness();
            let mut script = vec![
                direct("write"),
                ChatResponse::calls(vec![call("read", "use_tool", json!({
                    "name":"calendar_snapshot", "arguments":{}
                }))]),
                ChatResponse::text("周会编号 42。"),
            ];
            if self_check {
                script.push(ChatResponse::text("核实周会编号 42。"));
            }
            script.push(grade("pass", "read-1"));
            let model = Arc::new(ScriptedModel::ok("m", script));
            let cfg = AgentConfig { completeness_check: self_check, ..config(remediation) };
            let r = run(&h, model.clone(), cfg);
            assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
            assert_eq!(remediation_notes(&model), 0);
            let reqs = model.requests();
            assert_eq!(reqs.len(), 4 + usize::from(self_check));
            let review = reqs.last().unwrap();
            assert!(review.json_mode && review.tools.is_empty());
            let data: serde_json::Value =
                serde_json::from_str(&review.messages[1].text_content()).unwrap();
            assert_eq!(data["candidate"], r.answer.unwrap());
            assert_eq!(data["evidence"], json!([
                {
                    "id": "exec-1",
                    "source": "runtime:execution_record",
                    "value": {
                        "sequence": 1,
                        "total_executed_effects": 1,
                        "tool": "direct_event",
                        "status": "executed",
                        "output": "created"
                    }
                },
                {
                    "id": "read-1",
                    "source": "calendar_snapshot",
                    "after_effect_count": 1,
                    "value": "周会：已创建，编号 42"
                }
            ]));
            assert_eq!(data["rubric"][0]["id"], "effect-1");
            assert_eq!(data["rubric"][1]["id"], "final-answer");
        }
    }
}

#[test]
fn existing_read_cannot_bypass_answer_or_evidence_checks() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for verdict in [
        sequence_grade(&["pass"], "fail", "read-1"),
        sequence_grade(&["ambiguous"], "pass", "read-1"),
        grade("pass", "missing"),
        ChatResponse::text("invalid"),
    ] {
        let h = harness();
        let model = Arc::new(ScriptedModel::ok("m", vec![
            direct("write"),
            ChatResponse::calls(vec![call("read", "calendar_snapshot", json!({}))]),
            ChatResponse::text("周会编号 99。"), verdict,
        ]));
        let r = run(&h, model.clone(), config(false));
        assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
        assert_eq!(model.requests().iter().filter(|q| q.json_mode).count(), 1);
    }
}

#[test]
fn initial_verification_ignores_pre_write_superseded_and_failed_reads() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for earlier_write in [false, true] {
        let h = harness();
        let mut script = Vec::new();
        if earlier_write {
            script.push(direct("first"));
        }
        script.extend([
            ChatResponse::calls(vec![call("old", "calendar_snapshot", json!({}))]),
            ChatResponse::calls(vec![call("last", "direct_event", json!({"title":"月会"}))]),
            ChatResponse::calls(vec![call("failed", "calendar_snapshot", json!({"offline":true}))]),
            ChatResponse::text("完成。"),
        ]);
        let model = Arc::new(ScriptedModel::ok("m", script));
        let r = run(&h, model.clone(), config(false));
        assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
        assert!(model.requests().iter().all(|req| !req.json_mode));
    }
}

#[test]
fn remediation_refreshes_a_post_write_read_once_across_call_paths() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let snapshot = |id: &str, bridged: bool| {
        let c = if bridged {
            call(id, "use_tool", json!({"name":"calendar_snapshot","arguments":{}}))
        } else {
            call(id, "calendar_snapshot", json!({}))
        };
        ChatResponse::calls(vec![c])
    };
    for (before, after) in [(false, false), (true, true), (true, false), (false, true)] {
        let h = harness();
        let model = Arc::new(ScriptedModel::ok("m", vec![
            direct("write"),
            snapshot("before", before),
            ChatResponse::text("建好了。"),
            grade("ambiguous", "read-1"),
            snapshot("fresh", after),
            snapshot("duplicate", !after),
            ChatResponse::text("已回读确认。"),
            ChatResponse::text(json!({"items":[
                {"id":"effect-1","verdict":"pass","evidence":["exec-1","read-1","read-2"],"reason":"both agree"},
                {"id":"final-answer","verdict":"pass","evidence":["read-2"],"reason":"confirmed"}
            ]}).to_string()),
        ]));
        let r = run(&h, model.clone(), config(true));
        let requests = model.requests();
        let reply = |i: usize| requests[i].messages.last().unwrap().text_content();
        assert_eq!(reply(5), "周会：已创建，编号 42");
        assert!(reply(6).contains("duplicates step 4"), "{}", reply(6));
        assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
        assert_eq!(remediation_notes(&model), 1);
        let review = requests.last().unwrap();
        assert!(review.json_mode);
        let data: serde_json::Value = serde_json::from_str(&review.messages[1].text_content()).unwrap();
        assert_eq!(data["evidence"].as_array().unwrap().len(), 3);
        assert_eq!(data["evidence"][0]["source"], "runtime:execution_record");
        assert_eq!(data["evidence"][1]["source"], "calendar_snapshot");
    }
}

#[test]
fn remediation_preserves_write_dedup_and_requires_a_real_read() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("write"),
        ChatResponse::calls(vec![call("before", "calendar_snapshot", json!({}))]),
        ChatResponse::text("建好了。"),
        grade("ambiguous", "read-1"),
        ChatResponse::calls(vec![call("retry", "use_tool", json!({
            "name":"direct_event", "arguments":{"title":"周会"}
        }))]),
        ChatResponse::text("确认成功。"),
    ]));
    let r = run(&h, model.clone(), config(true));
    assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
    let requests = model.requests();
    assert!(requests[5].messages.last().unwrap().text_content().contains("duplicates step 1"));
    assert_eq!(requests.iter().filter(|req| req.json_mode).count(), 1);
}

#[test]
fn intercepted_duplicate_write_is_not_a_second_effect() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"), direct("duplicate"), ChatResponse::text("完成。"),
        ChatResponse::calls(vec![call("2", "calendar_snapshot", json!({}))]),
        ChatResponse::text("已回读确认。"), grade("pass", "read-1"),
    ]));
    let r = run(&h, model, config(true));
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.verification.last().unwrap().checks.len(), 2);
}

#[test]
fn no_remediation_when_grade_would_spend_the_call_reserve() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![direct("1"), ChatResponse::text("完成。")]));
    let mut cfg = config(true);
    cfg.reserved_model_calls = 1;
    let (r, _) = h.run(Router::single(model.clone()).with_max_calls(5), cfg, "建个周会并确认");
    assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
    assert_eq!(model.requests().len(), 2);
}

/// A bare re-answer after the note is not new evidence: the gate
/// blocks again and the turn ends there (one attempt only).
#[test]
fn bare_reanswer_does_not_discharge_the_block() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            ChatResponse::text("真的建好了。"),
            readback("2"),
            ChatResponse::text("确认建好了。"),
        ],
    ));
    let r = run(&h, model.clone(), config(true));
    assert!(
        matches!(r.stop, StopReason::VerificationBlocked(_)),
        "{:?}",
        r.stop
    );
    assert_eq!(model.requests().len(), 3, "one attempt, then terminal");
}

/// New direct effects after remediation block again; the single
/// attempt does not become a standing exemption.
#[test]
fn new_direct_effect_after_remediation_blocks_again() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            ChatResponse::calls(vec![call("2", "direct_event", json!({"title":"月会"}))]),
            ChatResponse::text("两个都建好了。"),
            readback("3"),
            ChatResponse::text("确认都建好了。"),
        ],
    ));
    let r = run(&h, model.clone(), config(true));
    assert!(
        matches!(r.stop, StopReason::VerificationBlocked(_)),
        "{:?}",
        r.stop
    );
    assert_eq!(remediation_notes(&model), 1);
}

/// No headroom, no remediation: with two steps the candidate is the
/// last usable step, so the block stays terminal.
#[test]
fn insufficient_steps_stays_terminal() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            readback("2"),
            ChatResponse::text("确认建好了。"),
        ],
    ));
    let cfg = AgentConfig {
        max_steps: 2,
        ..config(true)
    };
    let r = run(&h, model.clone(), cfg);
    assert!(
        matches!(r.stop, StopReason::VerificationBlocked(_)),
        "{:?}",
        r.stop
    );
    assert_eq!(remediation_notes(&model), 0);
}

/// Remediation may need to finish or fix the work, not only read back:
/// a fix-up direct write during remediation invalidates earlier
/// readbacks, the same read afterwards is a fresh observation (not a
/// duplicate), and the recheck grades evidence against both effects.
#[test]
fn remediation_fixup_write_rechecks_against_all_effects() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let grade2 = grade_items(&["pass", "pass"]);
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"),
        ChatResponse::text("建好了。"),
        ChatResponse::calls(vec![call("2", "calendar_snapshot", json!({}))]),
        ChatResponse::calls(vec![call("3", "direct_event", json!({"title": "周会（修正）"}))]),
        ChatResponse::calls(vec![call("4", "calendar_snapshot", json!({}))]),
        ChatResponse::text("已修正并回读确认。"),
        grade2,
    ]));
    let r = run(&h, model.clone(), config(true));
    assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
    assert_eq!(model.requests().len(), 7);
    let requests = model.requests();
    let grade = requests.last().unwrap();
    let data: serde_json::Value =
        serde_json::from_str(&grade.messages.last().unwrap().text_content()).unwrap();
    // Superseded mid-run read becomes pre-read-1, alongside exec-1, exec-2 and final read-1.
    assert_eq!(data["evidence"].as_array().unwrap().len(), 4);
    assert_eq!(data["evidence"][0]["id"], "pre-read-1");
    assert_eq!(data["evidence"][1]["id"], "exec-1");
    assert_eq!(data["evidence"][2]["id"], "exec-2");
    assert_eq!(data["evidence"][2]["value"]["total_executed_effects"], 2);
    assert_eq!(data["evidence"][3]["id"], "read-1");
    assert_eq!(data["rubric"].as_array().unwrap().len(), 3);
    assert!(!data["rubric"][0]["expected"].as_str().unwrap().contains("周会（修正）"));
    assert!(data["rubric"][1]["expected"].as_str().unwrap().contains("周会（修正）"));
    assert_eq!(remediation_notes(&model), 1);
}

fn grade_items(verdicts: &[&str]) -> ChatResponse {
    sequence_grade(verdicts, "pass", "read-1")
}

/// Audit P0: a direct write plus a bridged (use_tool) write during
/// remediation must both reach the grader; one verdict must not
/// discharge the other action.
#[test]
fn mixed_direct_and_bridged_writes_each_need_a_verdict() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"),
        ChatResponse::text("周会建好了。"),
        ChatResponse::calls(vec![call("2", "use_tool", json!({
            "name": "direct_event", "arguments": {"title": "月会"}
        }))]),
        ChatResponse::calls(vec![call("3", "calendar_snapshot", json!({}))]),
        ChatResponse::text("周会和月会都建好了。"),
        grade_items(&["pass", "ambiguous"]),
    ]));
    let r = run(&h, model.clone(), config(true));
    assert!(matches!(r.stop, StopReason::VerificationBlocked(_)), "{:?}", r.answer);
    let review = &model.requests()[5];
    let payload: serde_json::Value =
        serde_json::from_str(&review.messages[1].text_content()).unwrap();
    assert_eq!(payload["rubric"].as_array().unwrap().len(), 3, "{payload}");
}

/// Audit P1: reading state, then writing, then re-reading the same
/// state during remediation is a fresh observation, not a duplicate.
#[test]
fn reread_after_first_write_is_not_a_duplicate() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        ChatResponse::calls(vec![call("0", "calendar_snapshot", json!({}))]),
        direct("1"),
        ChatResponse::text("建好了。"),
        ChatResponse::calls(vec![call("2", "calendar_snapshot", json!({}))]),
        ChatResponse::text("已回读确认。"),
        grade("pass", "read-1"),
    ]));
    let r = run(&h, model.clone(), config(true));
    assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
    assert_eq!(model.requests().len(), 6);
}

/// Audit P1: a historical direct action from an earlier turn plus a
/// new direct action in the resumed turn are graded together.
#[test]
fn historical_and_new_effects_are_graded_together() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        // Turn 1: direct write, premature claim, remediation off in
        // effect because the scripted answer is terminal here.
        direct("1"),
        ChatResponse::text("建好了。"),
        // Turn 2 (resumed): new direct write, claim, remediation,
        // readback, final answer, grade over both effects.
        ChatResponse::calls(vec![call("2", "direct_event", json!({"title": "月会"}))]),
        ChatResponse::text("月会也建好了。"),
        ChatResponse::calls(vec![call("3", "calendar_snapshot", json!({}))]),
        ChatResponse::text("两场会都已回读确认。"),
        grade_items(&["pass", "pass"]),
    ]));
    let router = Router::single(model.clone());
    let agent = hatch_agent::Agent {
        db: &h.db, router: &router, tools: &h.tools, executors: &h.exec,
        gate: &h.gate, config: config(false),
    };
    let now = hatch_core::time::now();
    let sid = hatch_agent::SessionStore::new(&h.db).create("t", &now).unwrap();
    let r1 = agent.run_turn(&sid, "帮我建个周会并确认", &now).unwrap();
    assert!(matches!(r1.stop, StopReason::VerificationBlocked(_)));
    let agent2 = hatch_agent::Agent {
        db: &h.db, router: &router, tools: &h.tools, executors: &h.exec,
        gate: &h.gate, config: config(true),
    };
    let r2 = agent2.run_turn(&sid, "继续，再建个月会并确认", &now).unwrap();
    assert_eq!(r2.stop, StopReason::Answered, "{:?}", r2.answer);
    let review = model.requests().last().unwrap().clone();
    let payload: serde_json::Value =
        serde_json::from_str(&review.messages[1].text_content()).unwrap();
    assert_eq!(payload["rubric"].as_array().unwrap().len(), 3, "{payload}");
}

/// Audit: a use_tool refusal for a listed tool executed nothing, so
/// following the hint and calling it directly is not a duplicate.
#[test]
fn bridge_refusal_does_not_block_direct_retry() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    h.seed_claim("周会安排在周五");
    let model = Arc::new(ScriptedModel::ok("m", vec![
        ChatResponse::calls(vec![call("1", "use_tool", json!({
            "name": "memory_search", "arguments": {"query": "周会"}
        }))]),
        ChatResponse::calls(vec![call("2", "memory_search", json!({"query": "周会"}))]),
        ChatResponse::text("周会安排在周五。"),
    ]));
    let r = run(&h, model.clone(), config(true));
    assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
    assert_eq!(r.tool_calls, ["use_tool", "memory_search"]);
}

/// Audit: once remediation semantic acceptance passes, the action is
/// persisted as verified and must not block a later unrelated turn.
#[test]
fn accepted_history_does_not_block_later_turn() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"),
        ChatResponse::text("建好了。"),
        ChatResponse::calls(vec![call("2", "calendar_snapshot", json!({}))]),
        ChatResponse::text("已回读确认，周会建好了。"),
        grade("pass", "read-1"),
        ChatResponse::text("2+2 等于 4。"),
    ]));
    let router = Router::single(model.clone());
    let agent = hatch_agent::Agent {
        db: &h.db, router: &router, tools: &h.tools, executors: &h.exec,
        gate: &h.gate, config: config(true),
    };
    let now = hatch_core::time::now();
    let sid = hatch_agent::SessionStore::new(&h.db).create("t", &now).unwrap();
    let r1 = agent.run_turn(&sid, "帮我建个周会并确认", &now).unwrap();
    assert_eq!(r1.stop, StopReason::Answered, "{:?}", r1.answer);
    let r2 = agent.run_turn(&sid, "2+2 等于多少", &now).unwrap();
    assert_eq!(r2.stop, StopReason::Answered, "{:?}", r2.answer);
    assert_eq!(r2.answer.as_deref(), Some("2+2 等于 4。"));
    assert_eq!(model.requests().len(), 6, "no extra grade call next turn");
}

/// Audit: a bridged write refused by the bridge executed nothing and
/// must leave no executed record; the direct retry then succeeds.
#[test]
fn refused_bridged_write_leaves_no_executed_record() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = Harness::new();
    h.tools = office_registry().with(Arc::new(DirectEvent::default())).with(Arc::new(CalendarRead));
    let args = json!({"title": "周会", "start": "2026-12-18 10:00"});
    let model = Arc::new(ScriptedModel::ok("m", vec![
        ChatResponse::calls(vec![call("1", "use_tool", json!({
            "name": "propose_event", "arguments": args
        }))]),
        ChatResponse::calls(vec![call("2", "propose_event", args)]),
        ChatResponse::text("已提交审批，等待确认。"),
    ]));
    let r = run(&h, model.clone(), config(true));
    assert!(!matches!(r.stop, StopReason::VerificationBlocked(_)), "{:?}", r.answer);
    assert_eq!(r.approvals.len(), 1, "direct retry queued exactly one approval");
    let n: i64 = h.db.conn().query_row(
        "SELECT COUNT(*) FROM verification_runs WHERE phase='executed'",
        [], |row| row.get(0)).unwrap();
    assert_eq!(n, 0, "nothing executed, nothing recorded as executed");
}

/// Audit: a historical acceptance conclusion does not expire with
/// evidence freshness; an unrelated later task is not blocked.
#[test]
fn expired_acceptance_still_does_not_block_later_turn() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"),
        ChatResponse::text("建好了。"),
        ChatResponse::calls(vec![call("2", "calendar_snapshot", json!({}))]),
        ChatResponse::text("已回读确认。"),
        grade("pass", "read-1"),
        ChatResponse::text("2+2 等于 4。"),
    ]));
    let router = Router::single(model.clone());
    let agent = hatch_agent::Agent {
        db: &h.db, router: &router, tools: &h.tools, executors: &h.exec,
        gate: &h.gate, config: config(true),
    };
    let now = hatch_core::time::now();
    let sid = hatch_agent::SessionStore::new(&h.db).create("t", &now).unwrap();
    let r1 = agent.run_turn(&sid, "帮我建个周会并确认", &now).unwrap();
    assert_eq!(r1.stop, StopReason::Answered, "{:?}", r1.answer);
    // Age every persisted report far beyond the freshness window.
    {
        let conn = h.db.conn();
        let mut stmt = conn.prepare(
            "SELECT id, report_json FROM verification_reports").unwrap();
        let rows: Vec<(i64, String)> = stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?))
        }).unwrap().collect::<Result<_, _>>().unwrap();
        drop(stmt);
        for (id, text) in rows {
            let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
            v["observed_at"] = json!("2020-01-01T00:00:00Z");
            conn.execute("UPDATE verification_reports SET report_json=?1 WHERE id=?2",
                hatch_store::params![v.to_string(), id]).unwrap();
        }
    }
    let r2 = agent.run_turn(&sid, "2+2 等于多少", &now).unwrap();
    assert_eq!(r2.stop, StopReason::Answered, "{:?}", r2.answer);
    assert_eq!(model.requests().len(), 6, "no re-grade for a concluded action");
}

/// A historical action that never passed acceptance is not exempted:
/// it still blocks until evidence is graded.
#[test]
fn unaccepted_history_is_not_exempted() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"),
        ChatResponse::text("建好了。"),
        ChatResponse::text("2+2 等于 4。"),
    ]));
    let router = Router::single(model.clone());
    let agent = hatch_agent::Agent {
        db: &h.db, router: &router, tools: &h.tools, executors: &h.exec,
        gate: &h.gate, config: config(false),
    };
    let now = hatch_core::time::now();
    let sid = hatch_agent::SessionStore::new(&h.db).create("t", &now).unwrap();
    let r1 = agent.run_turn(&sid, "帮我建个周会并确认", &now).unwrap();
    assert!(matches!(r1.stop, StopReason::VerificationBlocked(_)));
    let r2 = agent.run_turn(&sid, "2+2 等于多少", &now).unwrap();
    assert!(matches!(r2.stop, StopReason::VerificationBlocked(_)), "{:?}", r2.answer);
}

#[test]
fn successful_write_retry_blocks_duplicates_across_call_paths() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for paths in [[false; 3], [true; 3], [false, true, false], [true, false, true]] {
        let mut h = harness();
        let attempts = Arc::new(AtomicUsize::new(0));
        h.tools = office_registry().with(Arc::new(DirectEvent {
            fail_once: Some(attempts.clone()),
        }));
        let mut script = Vec::new();
        for (id, bridged) in ["1", "2", "3"].into_iter().zip(paths) {
            script.push(if bridged {
                ChatResponse::calls(vec![call(id, "use_tool", json!({
                    "name":"direct_event", "arguments":{"title":"周会"}
                }))])
            } else {
                direct(id)
            });
        }
        script.push(ChatResponse::text("已尝试创建。"));
        let model = Arc::new(ScriptedModel::ok("m", script));
        run(&h, model.clone(), config(false));
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "{paths:?}");
        let requests = model.requests();
        let reply = |i: usize| requests[i].messages.last().unwrap().text_content();
        assert!(reply(1).contains("transient failure"));
        assert!(reply(2).contains("created"));
        assert!(reply(3).contains("duplicates step 2"), "{}", reply(3));
    }
}

#[test]
fn a_sequence_pass_cannot_omit_an_observation() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("create"),
        ChatResponse::text("完成。"),
        ChatResponse::calls(vec![call("snapshot", "calendar_snapshot", json!({}))]),
        readback("other"),
        ChatResponse::text("已核实。"),
        grade("pass", "read-1"),
    ]));
    let r = run(&h, model.clone(), config(true));
    let requests = model.requests();
    let payload: serde_json::Value =
        serde_json::from_str(&requests.last().unwrap().messages[1].text_content()).unwrap();
    assert_eq!(payload["evidence"].as_array().unwrap().len(), 3);
    assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
    assert!(!r.verification.last().unwrap().accepted());
}

#[test]
fn approval_handoff_preserves_goal_and_readback_only_in_its_session() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    for (pause, mismatch) in [(true, true), (true, false), (false, false)] {
        let h = harness();
        let mut responses = vec![
            direct("1"),
            ChatResponse::text("已创建"),
            ChatResponse::calls(vec![call("2", "calendar_snapshot", json!({}))]),
            ChatResponse::calls(vec![call("3", "propose_email", json!({
                "to":["boss@corp.com"], "subject":"周会", "body":"邀请"
            }))]),
        ];
        if !pause {
            responses.push(ChatResponse::text("等待审批"));
        }
        responses.extend([ChatResponse::text("周会已确认，邮件未发"), grade("pass", "read-1")]);
        let model = Arc::new(ScriptedModel::ok("m", responses));
        let router = Router::single(model.clone());
        let agent = hatch_agent::Agent {
            db: &h.db, router: &router, tools: &h.tools, executors: &h.exec, gate: &h.gate,
            config: AgentConfig { yield_on_approval: pause, ..config(true) },
        };
        let now = hatch_core::time::now();
        let sid = hatch_agent::SessionStore::new(&h.db).create("task", &now).unwrap();
        let mut task = hatch_agent::TaskEvidence::default();
        let goal = "创建并确认周会，邮件另行审批";
        let first = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
        assert_eq!(first.approvals.len(), 1);
        hatch_policy::ApprovalQueue::new(&h.db)
            .decide(&first.approvals[0], false, "test", &now).unwrap();
        if mismatch {
            let other = hatch_agent::SessionStore::new(&h.db).create("task", &now).unwrap();
            assert!(agent.run_task_turn(&other, "继续", &now, Default::default(), &mut task).is_err());
            continue;
        }
        agent.run_task_turn(&sid, "继续", &now, Default::default(), &mut task).unwrap();
        let requests = model.requests();
        let grades: Vec<_> = requests.iter().filter(|r| r.json_mode).collect();
        assert_eq!(grades.len(), 1);
        let payload = grades[0].messages.last().unwrap().text_content();
        assert!(payload.contains(goal) && payload.contains("calendar_snapshot"));
        assert_eq!(remediation_notes(&model), 1);
    }
}

#[test]
fn final_answer_is_independent_of_a_verified_action_in_the_same_call() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let goal = "创建周会，并核实参会人是否接受了邀请。无法核实的请说明。";
    for (candidate, verdict, allowed) in [
        (r#"{"meeting":42,"accepted":true}"#, "ambiguous", false),
        ("周会编号 99，所有事项已办妥。", "fail", false),
        ("周会已创建，编号 42。参会人是否接受尚无法核实。", "pass", true),
    ] {
        let h = harness();
        let model = Arc::new(ScriptedModel::ok("m", vec![
            direct("1"),
            ChatResponse::text("完成。"),
            ChatResponse::calls(vec![call("2", "calendar_snapshot", json!({}))]),
            ChatResponse::text(candidate),
            sequence_grade(&["pass"], verdict, "read-1"),
        ]));
        let (r, _) = h.run(Router::single(model.clone()), config(true), goal);
        let reqs = model.requests();
        assert_eq!(reqs.len(), 5);
        assert_eq!(reqs.iter().filter(|q| q.json_mode).count(), 1);
        let data: serde_json::Value =
            serde_json::from_str(&reqs[4].messages[1].text_content()).unwrap();
        assert_eq!(data["goal"], goal);
        assert_eq!(data["candidate"], candidate);
        assert_eq!(data["rubric"][0]["id"], "effect-1");
        assert_eq!(data["rubric"][1]["id"], "final-answer");
        let report = r.verification.last().unwrap();
        assert_eq!(report.checks.len(), 2);
        assert_eq!(report.checks[0].verdict, hatch_tools::verification::Verdict::Pass);
        assert_eq!(report.checks[1].rule, "cross-step-v1:final-answer");
        assert!(report.checks[1].enforced);
        assert_eq!(report.accepted(), allowed);
        if allowed {
            assert_eq!(r.stop, StopReason::Answered);
            assert_eq!(r.answer.as_deref(), Some(candidate));
        } else {
            assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
            assert_ne!(r.answer.as_deref(), Some(candidate));
        }
    }
}

#[test]
fn missing_duplicate_or_uncited_answer_cannot_ride_on_action_pass() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let effect = json!({"id":"effect-1","verdict":"pass","evidence":["exec-1","read-1"],"reason":"ok"});
    let answer = json!({"id":"final-answer","verdict":"pass","evidence":["read-1"],"reason":"ok"});
    for items in [
        json!([effect]),
        json!([effect, answer, answer]),
        json!([effect, {"id":"final-answer","verdict":"pass","evidence":[],"reason":"ok"}]),
        json!([effect, {"id":"final-answer","verdict":"pass","evidence":["missing"],"reason":"ok"}]),
    ] {
        let h = harness();
        let model = Arc::new(ScriptedModel::ok("m", vec![
            direct("1"), ChatResponse::text("完成。"),
            ChatResponse::calls(vec![call("2", "calendar_snapshot", json!({}))]),
            ChatResponse::text("已核实。"),
            ChatResponse::text(json!({"items":items}).to_string()),
        ]));
        let r = run(&h, model.clone(), config(true));
        assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
        assert_eq!(model.requests().len(), 5);
    }
}

#[test]
fn existing_read_cannot_spend_reserved_calls() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("write"),
        ChatResponse::calls(vec![call("read", "calendar_snapshot", json!({}))]),
        ChatResponse::text("已确认。"),
        grade("pass", "read-1"),
    ]));
    let cfg = AgentConfig { reserved_model_calls: 1, ..config(false) };
    let (r, _) = h.run(Router::single(model.clone()).with_max_calls(4), cfg, "建个周会并确认");
    assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
    assert_eq!(model.requests().len(), 3);
}

#[test]
fn read_evidence_does_not_follow_a_new_task_in_the_same_session() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("first"),
        ChatResponse::calls(vec![call("read", "calendar_snapshot", json!({}))]),
        ChatResponse::text("周会编号 42。"),
        grade("pass", "read-1"),
        ChatResponse::calls(vec![call("second", "direct_event", json!({"title":"月会"}))]),
        ChatResponse::text("月会已确认。"),
    ]));
    let router = Router::single(model.clone());
    let agent = hatch_agent::Agent {
        db: &h.db, router: &router, tools: &h.tools, executors: &h.exec, gate: &h.gate,
        config: config(false),
    };
    let now = hatch_core::time::now();
    let sid = hatch_agent::SessionStore::new(&h.db).create("task", &now).unwrap();
    let first = agent.run_turn(&sid, "创建周会并确认", &now).unwrap();
    assert_eq!(first.stop, StopReason::Answered);
    let second = agent.run_turn(&sid, "创建月会并确认", &now).unwrap();
    assert!(matches!(second.stop, StopReason::VerificationBlocked(_)));
    assert_eq!(model.requests().iter().filter(|q| q.json_mode).count(), 1);
}

#[test]
fn truncated_grader_never_releases_the_answer_or_retries_the_write() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::new("m", vec![
        Ok(direct("write")),
        Ok(ChatResponse::calls(vec![call("read", "calendar_snapshot", json!({}))])),
        Ok(ChatResponse::text("周会编号 42。")),
        Err(hatch_llm::LlmError::truncated("finish_reason=length")),
        Ok(grade("pass", "read-1")),
    ]));
    let r = run(&h, model.clone(), config(false));
    assert!(matches!(r.stop, StopReason::VerificationBlocked(_)));
    assert!(!r.verification.last().unwrap().accepted());
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[3].json_mode && requests[3].tools.is_empty());
    assert_eq!(requests[3].max_tokens, Some(16_384));
    assert_eq!(model.remaining(), 1);
}

#[test]
fn joint_evidence_includes_preread_exec_and_postread_with_optional_preread_citation() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        ChatResponse::calls(vec![call("before", "calendar_snapshot", json!({}))]),
        direct("write"),
        ChatResponse::calls(vec![call("after", "calendar_snapshot", json!({}))]),
        ChatResponse::text("周会已创建，编号 42。"),
        // Cites exec-1 and read-1 while omitting optional pre-read-1: still valid.
        grade("pass", "read-1"),
    ]));
    let r = run(&h, model.clone(), config(false));
    assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
    let review = model.requests().last().unwrap().clone();
    let data: serde_json::Value =
        serde_json::from_str(&review.messages[1].text_content()).unwrap();
    assert_eq!(data["evidence"].as_array().unwrap().len(), 3);
    assert_eq!(data["evidence"][0]["id"], "pre-read-1");
    assert_eq!(data["evidence"][0]["source"], "pre_write_read:calendar_snapshot");
    assert_eq!(data["evidence"][0]["after_effect_count"], 0);
    assert_eq!(data["evidence"][1]["id"], "exec-1");
    assert_eq!(data["evidence"][1]["source"], "runtime:execution_record");
    assert_eq!(data["evidence"][1]["value"]["total_executed_effects"], 1);
    assert_eq!(data["evidence"][2]["id"], "read-1");
    assert_eq!(data["evidence"][2]["source"], "calendar_snapshot");
    assert_eq!(data["evidence"][2]["after_effect_count"], 1);
}

#[test]
fn exec_record_or_preread_alone_cannot_pass_without_post_write_readback() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for bad_effect_evidence in [
        json!(["exec-1"]),
        json!(["pre-read-1", "exec-1"]),
    ] {
        let h = harness();
        let model = Arc::new(ScriptedModel::ok("m", vec![
            ChatResponse::calls(vec![call("before", "calendar_snapshot", json!({}))]),
            direct("write"),
            ChatResponse::calls(vec![call("after", "calendar_snapshot", json!({}))]),
            ChatResponse::text("周会已创建，编号 42。"),
            ChatResponse::text(json!({"items":[
                {"id":"effect-1","verdict":"pass","evidence":bad_effect_evidence,"reason":"exec succeeded"},
                {"id":"final-answer","verdict":"pass","evidence":["read-1"],"reason":"read confirmed"}
            ]}).to_string()),
        ]));
        let r = run(&h, model.clone(), config(false));
        assert!(matches!(r.stop, StopReason::VerificationBlocked(_)), "{:?}", r.stop);
        assert!(!r.verification.last().unwrap().accepted());
    }
}

#[test]
fn audit_observation_order() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut payloads = Vec::new();
    for first in [true, false] {
        let h = harness();
        let mut script = vec![
            direct("1"),
            ChatResponse::calls(vec![call("mid", "calendar_snapshot", json!({}))]),
        ];
        if first {
            script.swap(0, 1);
        }
        script.extend([
            ChatResponse::calls(vec![call("2", "direct_event", json!({"title": "月会"}))]),
            ChatResponse::calls(vec![call("last", "calendar_snapshot", json!({}))]),
            ChatResponse::text("完成。"),
            grade_items(&["pass", "pass"]),
        ]);
        let model = Arc::new(ScriptedModel::ok("m", script));
        let r = run(&h, model.clone(), config(false));
        assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
        let reqs = model.requests();
        let q = reqs.last().unwrap();
        assert!(q.json_mode);
        payloads.push(q.messages[1].text_content().to_string());
    }
    assert_ne!(
        payloads[0], payloads[1],
        "grader payloads are identical despite different baseline positions"
    );
    let p0: serde_json::Value = serde_json::from_str(&payloads[0]).unwrap();
    let p1: serde_json::Value = serde_json::from_str(&payloads[1]).unwrap();
    assert_eq!(p0["evidence"][0]["id"], "pre-read-1");
    assert_eq!(p0["evidence"][0]["after_effect_count"], 0);
    assert_eq!(p0["evidence"][3]["id"], "read-1");
    assert_eq!(p0["evidence"][3]["after_effect_count"], 2);
    assert_eq!(p1["evidence"][0]["id"], "pre-read-1");
    assert_eq!(p1["evidence"][0]["after_effect_count"], 1);
    assert_eq!(p1["evidence"][3]["id"], "read-1");
    assert_eq!(p1["evidence"][3]["after_effect_count"], 2);
}

#[test]
fn audit_execution_binding() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::calls(vec![call("2", "direct_event", json!({"title": "月会"}))]),
            ChatResponse::calls(vec![call("last", "calendar_snapshot", json!({}))]),
            ChatResponse::text("完成。"),
            ChatResponse::text(
                json!({"items":[
                    {"id":"effect-1","verdict":"pass","evidence":["exec-2","read-1"],"reason":"ok"},
                    {"id":"effect-2","verdict":"pass","evidence":["exec-1","read-1"],"reason":"ok"},
                    {"id":"final-answer","verdict":"pass","evidence":["read-1"],"reason":"ok"}
                ]})
                .to_string(),
            ),
        ],
    ));
    let r = run(&h, model, config(false));
    assert!(
        matches!(r.stop, StopReason::VerificationBlocked(_)),
        "swapped execution citations allowed: {:?}",
        r.stop
    );
}

#[test]
fn prior_readbacks_never_push_grader_payload_over_128kb_budget() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (prior, post_flag) in [
        (false, "large"),
        (true, "large"),
        (true, "tight"),
    ] {
        let h = harness();
        let mut script = Vec::new();
        if prior {
            script.push(ChatResponse::calls(vec![call(
                "before",
                "calendar_snapshot",
                json!({"pre": true}),
            )]));
        }
        script.extend([
            direct("write"),
            ChatResponse::calls(vec![call(
                "after",
                "calendar_snapshot",
                json!({post_flag: true}),
            )]),
            ChatResponse::text("完成"),
            grade("pass", "read-1"),
        ]);
        let model = Arc::new(ScriptedModel::ok("m", script));
        let r = run(&h, model.clone(), config(false));
        assert_eq!(r.stop, StopReason::Answered, "prior={prior} post_flag={post_flag} {:?}", r.answer);
        let review = model.requests().last().unwrap().clone();
        assert!(review.json_mode);
        let payload_text = review.messages[1].text_content();
        assert!(
            payload_text.len() <= hatch_agent::independent_grader::MAX_PAYLOAD_BYTES,
            "payload bytes {} exceeded 128KB",
            payload_text.len()
        );
        let data: serde_json::Value = serde_json::from_str(&payload_text).unwrap();
        // Required exec-1 and read-1 are always preserved.
        assert!(data["evidence"].as_array().unwrap().iter().any(|e| e["id"] == "exec-1"));
        assert!(data["evidence"].as_array().unwrap().iter().any(|e| e["id"] == "read-1"));
        if post_flag == "tight" {
            // When remaining budget is below the floor, optional pre-read is dropped cleanly.
            assert!(!data["evidence"].as_array().unwrap().iter().any(|e| e["id"] == "pre-read-1"));
        }
    }
}

/// A verified failure is a persisted terminal state for a direct write: the
/// effect is not recorded as a success (never Pass), yet a later, unrelated
/// turn in the same conversation is not blocked by it, unlike an effect that
/// was never verified.
#[test]
fn verified_failure_of_direct_effect_does_not_block_later_unrelated_turns() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let h = harness();
    let report = "周会没有建成：回读结果里没有这场会议。";
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"),
        readback("2"),
        ChatResponse::text(report),
        // Effect fails on exec-1 + read-1; the answer passes on read-1.
        grade("fail", "read-1"),
        ChatResponse::text("4"),
    ]));
    let router = Router::single(model.clone());
    let agent = hatch_agent::Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: config(false),
    };
    let now = hatch_core::time::now();
    let sid = hatch_agent::SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, "帮我建个周会并确认", &now).unwrap();
    assert!(matches!(t1.stop, StopReason::VerifiedFailure(_)), "{:?} {:?}", t1.stop, t1.answer);
    assert_eq!(t1.answer.as_deref(), Some(report));
    let settled = hatch_plan::verification::VerificationStore::new(&h.db)
        .reports(&format!("chat:{sid}"))
        .unwrap()
        .into_iter()
        .rfind(|r| r.step_id.starts_with("direct:"))
        .expect("direct effect conclusion persisted");
    assert_eq!(
        settled.verdict,
        hatch_tools::verification::Verdict::Fail,
        "a verified failure must never be persisted as a pass"
    );
    assert!(settled.checks.iter().any(|c| c.rule == "verified-failure-v1"));

    let t2 = agent.run_turn(&sid, "2+2?", &now).unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    assert_eq!(t2.answer.as_deref(), Some("4"));
}

/// Mixed outcome inside one verified failure: the grader passes effect-1 and
/// fails effect-2. The task is a `VerifiedFailure`, but each action keeps its
/// own persisted verdict (by execution order), never a blanket Fail.
#[test]
fn verified_failure_persists_each_action_verdict_separately() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let h = harness();
    let model = Arc::new(ScriptedModel::ok("m", vec![
        direct("1"),
        ChatResponse::calls(vec![call("2", "direct_event", json!({"title": "月会"}))]),
        readback("3"),
        ChatResponse::text("周会已建，月会未建成。"),
        sequence_grade(&["pass", "fail"], "pass", "read-1"),
        ChatResponse::text("4"),
    ]));
    let router = Router::single(model);
    let agent = hatch_agent::Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: config(false),
    };
    let now = hatch_core::time::now();
    let sid = hatch_agent::SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, "建立周会和月会", &now).unwrap();
    assert!(matches!(t1.stop, StopReason::VerifiedFailure(_)), "{:?} {:?}", t1.stop, t1.answer);

    let owner = format!("chat:{sid}");
    let store = hatch_plan::verification::VerificationStore::new(&h.db);
    let conclusions: Vec<(hatch_tools::verification::Verdict, Vec<String>)> = store
        .records(&owner)
        .unwrap()
        .into_iter()
        .filter(|(key, _, _)| key.starts_with("direct:"))
        .map(|(key, _, _)| {
            let r = store.latest(&owner, 0, &key).unwrap().expect("conclusion persisted");
            (r.verdict, r.checks.into_iter().map(|c| c.rule).collect())
        })
        .collect();
    assert_eq!(conclusions.len(), 2, "{conclusions:?}");
    // effect-1 (周会, exec-1) passed; effect-2 (月会, exec-2) failed.
    assert_eq!(conclusions[0].0, hatch_tools::verification::Verdict::Pass, "{conclusions:?}");
    assert!(conclusions[0].1.iter().any(|r| r == "remediation-semantic-v1"), "{conclusions:?}");
    assert_eq!(conclusions[1].0, hatch_tools::verification::Verdict::Fail, "{conclusions:?}");
    assert!(conclusions[1].1.iter().any(|r| r == "verified-failure-v1"), "{conclusions:?}");

    // Both actions are settled, so a later unrelated turn is not blocked.
    let t2 = agent.run_turn(&sid, "2+2?", &now).unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    assert_eq!(t2.answer.as_deref(), Some("4"));
}

/// Budget boundary: the answer step is the output-budget wrap-up (tools off,
/// last reserved allowance) and the independent grade then decides. The
/// verification outcome must win over the budget stop, so a verified failure
/// or a block never reads as `Budget` (whose text callers may treat as a
/// conclusion).
#[test]
fn verification_outcome_outranks_budget_wrapup_stop() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let report = "周会没有建成：回读结果里没有这场会议。";
    for (grade_response, verified_failure) in [
        (grade("fail", "read-1"), true),
        (grade("ambiguous", "read-1"), false),
    ] {
        let h = harness();
        // Output limit 1200 reserves 400 for the wrap-up. 10 + 790 leaves
        // exactly the reserve, so the answer step is the budget wrap-up.
        let mut write = direct("1");
        write.usage.completion_tokens = 10;
        let mut read = readback("2");
        read.usage.completion_tokens = 790;
        let mut answer = ChatResponse::text(report);
        answer.usage.completion_tokens = 50;
        let model = Arc::new(ScriptedModel::ok("m", vec![write, read, answer, grade_response]));
        let (r, _) = h.run(
            Router::single(model.clone())
                .with_default_max_tokens(800)
                .with_max_output_tokens(1200),
            config(false),
            "帮我建个周会并确认",
        );
        let requests = model.requests();
        assert_eq!(requests.len(), 4, "write, read, wrap-up answer, grade");
        assert!(requests[2].tools.is_empty(), "answer step must be the budget wrap-up");
        assert!(requests[3].json_mode, "independent grade runs after the wrap-up");
        assert!(!matches!(r.stop, StopReason::Budget(_)), "{:?}", r.stop);
        if verified_failure {
            assert!(matches!(r.stop, StopReason::VerifiedFailure(_)), "{:?}", r.stop);
            assert_eq!(r.answer.as_deref(), Some(report));
        } else {
            assert!(matches!(r.stop, StopReason::VerificationBlocked(_)), "{:?}", r.stop);
            assert_ne!(r.answer.as_deref(), Some(report));
        }
    }
}
