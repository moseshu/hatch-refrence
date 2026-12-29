//! Turn-end semantic grading (ReAct path) after rubric unification:
//! the rubric comes from the frozen acceptance contract (agent-bound
//! items, else the bound plan's), evidence is the executor's observed
//! projection when it has one, and L3 gates only when the layer is
//! enforced — in Observe the verdict is a shadow verdict.
//!
//! All models are scripted; zero real calls. The env switches are
//! process-wide, so every test here serializes on one lock.

use hatch_test_support::agent as common;

use common::{call, model, Harness};
use hatch_agent::{AgentConfig, StopReason};
use hatch_llm::{ChatResponse, Role};
use hatch_plan::acceptance::AcceptanceItem;
use hatch_plan::plan::{PlanStep, RiskLevel, StepStatus};
use hatch_plan::PlanStore;
use hatch_policy::{ActionClass, ApprovalQueue, NewApproval};
use hatch_office::office_registry;
use hatch_tools::builtin::{add_general_tools, GeneralTools};
use hatch_tools::verification::{EffectContract, EvidenceCheck, Layer, Verdict};
use hatch_tools::{execute_approved, ActionExecutor, ExecContext, ExecOutcome, ExecutorRegistry, WriteFileExecutor};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn verify_file_rewrite(
    drift: Option<&str>,
    version_gap: bool,
) -> (hatch_agent::TurnReport, String, String) {
    // A panicking semantic test may leave its switches set; this
    // scenario runs with semantic grading off.
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    std::env::remove_var("HATCH_ACCEPTANCE_ENFORCE");
    let mut h = Harness::new();
    h.exec = ExecutorRegistry::new().with(Arc::new(WriteFileExecutor));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("script.py");
    let origin = "chat:file-rewrite";
    let now = hatch_core::time::now();
    let queue = ApprovalQueue::new(&h.db);
    let submit = |content: &str, base_hash: Option<String>, created_at| {
        let id = queue.submit(&NewApproval {
            idempotency_key: format!("write-{content}"),
            kind: "write_file".into(),
            class: ActionClass::WriteFile,
            title: "Write script".into(),
            preview: "Write script".into(),
            payload: json!({"root": dir.path(), "path": "script.py", "content": content, "base_hash": base_hash}),
            reasons: vec![],
            origin: origin.into(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        }, &created_at).unwrap().id().to_string();
        queue.decide(&id, true, "", &now).unwrap();
        id
    };
    let base = if version_gap {
        "external version"
    } else {
        "v1"
    };
    // Enqueue v2 first, then execute v1 followed by v2 at the same clock time.
    let v2 = submit(
        "v2",
        Some(hatch_tools::checkpoint::content_hash(base.as_bytes())),
        now - chrono::Duration::seconds(1),
    );
    let v1 = submit("v1", None, now);
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &v1, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));
    if version_gap {
        std::fs::write(&file, base).unwrap();
    }
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &v2, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));
    if let Some(content) = drift {
        std::fs::write(&file, content).unwrap();
    }
    let (router, _) = model(|_| ChatResponse::text("脚本已更新。"));
    let config = AgentConfig {
        origin: Some(origin.into()),
        completeness_check: false,
        ..Default::default()
    };
    let (report, _) = h.run(router, config, "更新脚本");
    (report, v1, v2)
}

#[test]
fn final_file_version_follows_execution_order() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (report, _, v2) = verify_file_rewrite(None, false);
    assert_eq!(report.stop, StopReason::Answered);
    assert_eq!(report.verification.len(), 1);
    assert_eq!(report.verification[0].step_id, v2);
    assert_eq!(report.verification[0].verdict, Verdict::Pass);
}

#[test]
fn changed_final_file_version_blocks_the_turn() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (report, _, v2) = verify_file_rewrite(Some("unapproved version"), false);
    assert!(matches!(report.stop, StopReason::VerificationBlocked(_)));
    assert_eq!(report.verification.len(), 1);
    assert_eq!(report.verification[0].step_id, v2);
    assert_eq!(report.verification[0].verdict, Verdict::Fail);
}

#[test]
fn file_versions_with_a_gap_keep_both_checks() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (report, v1, v2) = verify_file_rewrite(None, true);
    assert!(matches!(report.stop, StopReason::VerificationBlocked(_)));
    assert_eq!(report.verification.len(), 2);
    assert!(report
        .verification
        .iter()
        .any(|r| r.step_id == v1 && r.verdict == Verdict::Fail));
    assert!(report
        .verification
        .iter()
        .any(|r| r.step_id == v2 && r.verdict == Verdict::Pass));
}

/// A `fetch_url` executor double: executes canned, verifies Pass,
/// and (optionally) projects observed fields.
struct StubFetch {
    observe_fields: bool,
}

impl ActionExecutor for StubFetch {
    fn write_target(&self, _payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::Nothing
    }

    fn kind(&self) -> &'static str {
        "fetch_url"
    }
    fn execute(&self, _p: &Value, _c: &ExecContext) -> hatch_core::Result<String> {
        Ok("URL: https://example.com/page\nHTTP 200\n\n页面正文：会议在 3 号会议室。".into())
    }
    fn contract(&self) -> EffectContract {
        EffectContract::ExternalEffect
    }
    fn verify(
        &self,
        _p: &Value,
        _r: &str,
        _c: &ExecContext,
    ) -> hatch_core::Result<EvidenceCheck> {
        Ok(EvidenceCheck {
            verdict: Verdict::Pass,
            ..EvidenceCheck::unknown("stub-fetch", "ok")
        })
    }
    fn observe(
        &self,
        _p: &Value,
        _r: &str,
        _c: &ExecContext,
    ) -> hatch_core::Result<BTreeMap<String, Value>> {
        if self.observe_fields {
            Ok(BTreeMap::from([
                ("fetch.url".into(), json!("https://example.com/page")),
                ("fetch.status".into(), json!(200)),
            ]))
        } else {
            Ok(Default::default())
        }
    }
}

fn harness(observe_fields: bool) -> Harness {
    let mut h = Harness::new();
    h.tools = add_general_tools(
        office_registry(),
        &GeneralTools {
            workspace: None,
            web_fetch: true,
            search_backend: None,
            max_command_timeout_secs: 60,
        },
    );
    h.exec = ExecutorRegistry::new().with(Arc::new(StubFetch { observe_fields }));
    h
}

/// Scripted model: fetch once, then answer; grader requests
/// (json_mode) get `verdict` for every rubric id, citing the first
/// evidence id on a pass.
fn scripted(verdict: &'static str) -> (hatch_llm::Router, common::Seen) {
    model(move |req| {
        if req.json_mode {
            let payload: Value = req
                .messages
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .and_then(|m| serde_json::from_str(&m.text_content()).ok())
                .unwrap_or(Value::Null);
            let ev_id = payload["evidence"][0]["id"].as_str().unwrap_or("").to_string();
            let items: Vec<Value> = payload["rubric"]
                .as_array()
                .map(|rs| {
                    rs.iter()
                        .map(|r| {
                            json!({
                                "id": r["id"],
                                "verdict": verdict,
                                "evidence": if verdict == "pass" { vec![ev_id.clone()] } else { vec![] },
                                "reason": "scripted verdict",
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            return ChatResponse::text(json!({"items": items}).to_string());
        }
        if req.messages.iter().any(|m| m.role == Role::Tool) {
            ChatResponse::text("页面说会议在 3 号会议室。")
        } else {
            ChatResponse::calls(vec![call(
                "c1",
                "web_fetch",
                json!({"url": "https://example.com/page"}),
            )])
        }
    })
}

/// The grader request payload (goal/rubric/evidence/candidate).
fn grader_payload(seen: &common::Seen) -> Value {
    let reqs = seen.lock().unwrap();
    let req = reqs
        .iter()
        .find(|r| r.json_mode)
        .expect("应有一次 grader 调用");
    req.messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .and_then(|m| serde_json::from_str(&m.text_content()).ok())
        .expect("grader payload 应是 JSON")
}

fn l3_report(report: &hatch_agent::TurnReport) -> &hatch_plan::verification::VerificationReport {
    report
        .verification
        .iter()
        .find(|r| r.checks.iter().any(|c| c.layer == Layer::L3))
        .expect("应有 L3 语义验收报告")
}

fn nl(id: &str, expected: &str) -> AcceptanceItem {
    AcceptanceItem::Nl {
        id: id.into(),
        expected: expected.into(),
    }
}

#[test]
fn contract_rubric_and_observed_evidence_observe_does_not_block() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_SEMANTIC_VERIFICATION", "1");
    std::env::remove_var("HATCH_ACCEPTANCE_ENFORCE");
    let h = harness(true);
    let (router, seen) = scripted("fail");
    let config = AgentConfig {
        completeness_check: false,
        acceptance: vec![nl("nl-1", "回答引用了页面来源")],
        ..Default::default()
    };
    let (report, _s) = h.run(router, config, "打开页面看看会议在哪");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    assert_eq!(report.stop, StopReason::Answered, "Observe 的 L3 Fail 不得拦回合");
    let r = l3_report(&report);
    assert_eq!(r.checks[0].rule, "cross-step-v1:nl-1");
    assert!(!r.checks[0].enforced);
    assert_eq!(r.shadow(), Verdict::Fail);
    assert_eq!(r.verdict, Verdict::NotApplicable, "门裁决只看 enforced 检查");

    let payload = grader_payload(&seen);
    assert_eq!(payload["rubric"][0]["id"], "nl-1");
    assert_eq!(payload["rubric"][0]["expected"], "回答引用了页面来源");
    assert_eq!(payload["evidence"][0]["source"], "fetch_url:observed");
    assert_eq!(payload["evidence"][0]["value"]["fetch.status"], 200);
}

#[test]
fn enforced_l3_fail_blocks_the_turn() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_SEMANTIC_VERIFICATION", "1");
    std::env::set_var("HATCH_ACCEPTANCE_ENFORCE", "l3");
    let h = harness(true);
    let (router, _seen) = scripted("fail");
    let config = AgentConfig {
        completeness_check: false,
        acceptance: vec![nl("nl-1", "回答引用了页面来源")],
        ..Default::default()
    };
    let (report, _s) = h.run(router, config, "打开页面看看会议在哪");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    std::env::remove_var("HATCH_ACCEPTANCE_ENFORCE");

    assert!(
        matches!(report.stop, StopReason::VerificationBlocked(_)),
        "Enforce 的 L3 Fail 应拦回合，实际 {:?}",
        report.stop
    );
    let r = l3_report(&report);
    assert!(r.checks[0].enforced);
    assert_eq!(r.verdict, Verdict::Fail);
}

#[test]
fn payload_fallback_evidence_and_goal_rubric_without_contract() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_SEMANTIC_VERIFICATION", "1");
    std::env::remove_var("HATCH_ACCEPTANCE_ENFORCE");
    let h = harness(false); // executor has no observed projection
    let (router, seen) = scripted("pass");
    let config = AgentConfig {
        completeness_check: false,
        ..Default::default()
    };
    let (report, _s) = h.run(router, config, "打开页面看看会议在哪");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    assert_eq!(report.stop, StopReason::Answered);
    let r = l3_report(&report);
    assert_eq!(r.checks[0].rule, "cross-step-v1:user-goal");
    assert_eq!(r.checks[0].verdict, Verdict::Pass);

    let payload = grader_payload(&seen);
    assert_eq!(payload["rubric"][0]["id"], "user-goal");
    assert!(
        payload["evidence"][0]["source"]
            .as_str()
            .unwrap()
            .contains("approved payload"),
        "无观测投影时证据应诚实标注为批准载荷"
    );
    assert_eq!(
        payload["evidence"][0]["value"]["url"], "https://example.com/page",
        "回退证据是批准载荷本身"
    );
}

#[test]
fn bound_plan_supplies_the_rubric() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_SEMANTIC_VERIFICATION", "1");
    std::env::remove_var("HATCH_ACCEPTANCE_ENFORCE");
    let h = harness(true);
    let store = PlanStore::new(&h.db);
    let plan = store
        .create(
            "test task",
            "",
            "",
            vec![PlanStep {
                id: "s1".into(),
                title: "读页面".into(),
                tool: "web_fetch".into(),
                arguments: json!({"url": "https://example.com/page"}),
                files: vec![],
                expected: "页面已读".into(),
                risk: RiskLevel::Low,
                status: StepStatus::Pending,
                output: String::new(),
                approval_id: None,
            }],
            true,
            &hatch_core::time::now(),
        )
        .unwrap();
    store
        .set_acceptance(&plan.id, &[nl("plan-nl", "回答注明会议地点")], &hatch_core::time::now())
        .unwrap();
    let (router, seen) = scripted("pass");
    let config = AgentConfig {
        completeness_check: false,
        plan_id: Some(plan.id.clone()),
        ..Default::default()
    };
    let (report, _s) = h.run(router, config, "打开页面看看会议在哪");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    assert_eq!(report.stop, StopReason::Answered);
    let r = l3_report(&report);
    assert_eq!(r.checks[0].rule, "cross-step-v1:plan-nl");
    let payload = grader_payload(&seen);
    assert_eq!(payload["rubric"][0]["expected"], "回答注明会议地点");
}

#[test]
fn contract_without_nl_items_skips_grading() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_SEMANTIC_VERIFICATION", "1");
    std::env::remove_var("HATCH_ACCEPTANCE_ENFORCE");
    let h = harness(true);
    let (router, seen) = scripted("fail");
    let config = AgentConfig {
        completeness_check: false,
        acceptance: vec![AcceptanceItem::Predicate {
            id: "p1".into(),
            left: hatch_plan::acceptance::FieldRef {
                step: "s1".into(),
                field: "fetch.status".into(),
            },
            op: hatch_plan::acceptance::PredicateOp::Equals,
            right: Some(hatch_plan::acceptance::Operand::Literal { value: json!(200) }),
            normalize: None,
        }],
        ..Default::default()
    };
    let (report, _s) = h.run(router, config, "打开页面看看会议在哪");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    assert_eq!(report.stop, StopReason::Answered);
    assert!(
        !seen.lock().unwrap().iter().any(|r| r.json_mode),
        "契约无 NL 项时不得调用 grader"
    );
    assert!(
        report
            .verification
            .iter()
            .all(|r| r.checks.iter().all(|c| c.layer != Layer::L3)),
        "不应产生 L3 报告"
    );
}

/// Bind the scripted receipt to the same tool version as a real MCP request.
fn mcp_request(db: &hatch_store::Db, payload: &mut Value) -> hatch_policy::ActionRequest {
    let cfg = hatch_mcp::McpServerConfig {
        name: "registry".into(),
        enabled: true,
        trust_new_tools: true,
        ..Default::default()
    };
    let tools = hatch_mcp::parse_tool_list(&json!({"tools": [
        {"name": "publish", "inputSchema": {"type": "object"}},
        {"name": "inspect", "inputSchema": {"type": "object"}}
    ]})).unwrap();
    let trust = hatch_mcp::TrustStore::new(db);
    trust.reconcile(&cfg, &tools, &hatch_core::time::now()).unwrap();
    let tool = payload["tool"].as_str().unwrap();
    let mut req = hatch_policy::ActionRequest::new(ActionClass::ThirdPartyCall, format!("MCP {tool}"));
    req.recipients = vec![hatch_policy::mcp_target(&cfg.name, tool)];
    req.versions = trust.grant_bindings(&req.recipients).unwrap();
    let subject = hatch_mcp::trust::tool_subject_for(&cfg.name, tool);
    payload[hatch_tools::executors::PAYLOAD_VERSION_KEY] = json!(req.versions[&subject]);
    req
}

struct StubMcpExec;

impl ActionExecutor for StubMcpExec {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["mcp", payload["server"].as_str().unwrap_or("")], payload["arguments"].clone())
    }

    fn kind(&self) -> &'static str {
        "mcp_call"
    }

    fn correction_target(&self, payload: &Value) -> Option<Vec<String>> {
        let server = payload.get("server")?.as_str()?;
        let tool = payload.get("tool")?.as_str()?;
        Some(vec!["mcp_call".into(), server.into(), tool.into()])
    }

    fn execute(&self, payload: &Value, _ctx: &ExecContext) -> hatch_core::Result<String> {
        Ok(payload["mock_receipt"]
            .as_str()
            .unwrap_or(r#"{"isError":false,"content":[{"type":"text","text":"ok"}]}"#)
            .to_string())
    }
}

fn run_mcp_route_sequence(
    steps: &[(&str, &str, &str, Option<usize>)],
) -> (hatch_agent::TurnReport, Vec<hatch_policy::Approval>, Vec<String>) {
    use hatch_policy::{Gatekeeper, PolicyConfig};
    use hatch_tools::{route_action, RouteOutcome};

    std::env::remove_var("HATCH_ACCEPTANCE_ENFORCE");
    let mut h = Harness::new();
    h.exec = ExecutorRegistry::new().with(Arc::new(StubMcpExec));
    let gate = Gatekeeper::new(PolicyConfig::default());
    let origin = "chat:mcp-correction";
    let now = hatch_core::time::now();
    let queue = ApprovalQueue::new(&h.db);
    let mut ids: Vec<String> = Vec::new();
    let mut approvals: Vec<hatch_policy::Approval> = Vec::new();
    for (idx, (key, tool, receipt, corrects_idx)) in steps.iter().enumerate() {
        // One second apart: the gate orders attempts by creation time.
        let at = now - chrono::Duration::seconds((steps.len() - idx) as i64);
        let mut payload = json!({
            "server": "registry",
            "tool": tool,
            "arguments": {"attempt": idx},
            "mock_receipt": receipt,
        });
        if let Some(target_idx) = corrects_idx {
            payload[hatch_tools::verification::PAYLOAD_CORRECTS_KEY] = json!(ids[*target_idx]);
        }
        let req = mcp_request(&h.db, &mut payload);
        let approval = NewApproval {
            idempotency_key: (*key).into(),
            kind: "mcp_call".into(),
            class: ActionClass::ThirdPartyCall,
            title: format!("MCP {tool} #{idx}"),
            preview: format!("MCP {tool}"),
            payload,
            reasons: vec![],
            origin: origin.into(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        };
        let id = match route_action(&h.db, &gate, &h.exec, &req, approval, &at) {
            Ok(RouteOutcome::Queued { id, .. }) => id,
            // A correction may be refused; the test then finds no approval.
            Err(hatch_core::Error::Denied(_)) if corrects_idx.is_some() => continue,
            other => panic!("expected Queued, got {other:?}"),
        };
        queue.decide(&id, true, "", &at).unwrap();
        assert!(matches!(
            execute_approved(&h.db, &h.exec, &id, &at).unwrap(),
            ExecOutcome::Executed(_)
        ));
        approvals.push(queue.get(&id).unwrap());
        ids.push(id);
    }
    let audit_events: Vec<String> = {
        let conn = h.db.conn();
        let mut stmt = conn
            .prepare("SELECT event FROM audit WHERE actor = ?1")
            .unwrap();
        let rows = stmt
            .query_map(hatch_store::params![origin], |r| r.get::<_, String>(0))
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    };
    let (router, _) = model(|_| ChatResponse::text("已完成登记并核对回读。"));
    let config = AgentConfig {
        origin: Some(origin.into()),
        completeness_check: false,
        ..Default::default()
    };
    let (report, _) = h.run(router, config, "确认状态");
    (report, approvals, audit_events)
}

#[test]
fn authorized_correction_links_retry_chain_and_delivers() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let (report, approvals, audit) = run_mcp_route_sequence(&[
        (
            "mcp-bad-format",
            "publish",
            r#"{"isError":true,"content":[{"type":"text","text":"invalid format"}]}"#,
            None,
        ),
        (
            "mcp-fixed",
            "publish",
            r#"{"isError":false,"content":[{"type":"text","text":"{\"status\":\"ok\"}"}]}"#,
            Some(0),
        ),
    ]);
    assert!(
        approvals[1]
            .idempotency_key
            .starts_with("mcp-bad-format#retry-"),
        "expected retry chain key, got {}",
        approvals[1].idempotency_key
    );
    assert!(
        approvals[1]
            .preview
            .contains(&format!("纠正此前执行报错的审批：{}", approvals[0].id)),
        "expected correction notice in preview: {}",
        approvals[1].preview
    );
    assert!(!audit.iter().any(|e| e == "correction_link_rejected"));
    assert_eq!(report.stop, StopReason::Answered);
    assert_eq!(report.answer.as_deref(), Some("已完成登记并核对回读。"));
}

#[test]
fn unlinked_second_call_on_same_tool_still_blocks() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let (report, _, _) = run_mcp_route_sequence(&[
        (
            "mcp-item-a-fail",
            "publish",
            r#"{"isError":true,"content":[{"type":"text","text":"invalid format"}]}"#,
            None,
        ),
        (
            "mcp-item-b-ok",
            "publish",
            r#"{"isError":false,"content":[{"type":"text","text":"{\"status\":\"ok\"}"}]}"#,
            None,
        ),
    ]);
    assert!(
        matches!(report.stop, StopReason::VerificationBlocked(_)),
        "same tool without explicit link must still block, got {:?}",
        report.stop
    );
}

/// What took effect is not done again in the name of a correction.
#[test]
fn correction_of_a_successful_approval_is_refused() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let (_, approvals, audit) = run_mcp_route_sequence(&[
        (
            "mcp-first-ok",
            "publish",
            r#"{"isError":false,"content":[{"type":"text","text":"{\"status\":\"ok\"}"}]}"#,
            None,
        ),
        (
            "mcp-redundant",
            "publish",
            r#"{"isError":true,"content":[{"type":"text","text":"already published"}]}"#,
            Some(0),
        ),
    ]);
    assert_eq!(approvals.len(), 1, "no second approval");
    assert!(audit.iter().any(|e| e == "correction_link_rejected"));
}

/// An empty receipt reports no error: the call counts as done.
#[test]
fn correction_of_an_empty_receipt_is_refused() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let (_, approvals, audit) = run_mcp_route_sequence(&[
        ("mcp-empty-receipt", "publish", "", None),
        (
            "mcp-later-ok",
            "publish",
            r#"{"isError":false,"content":[{"type":"text","text":"{\"status\":\"ok\"}"}]}"#,
            Some(0),
        ),
    ]);
    assert_eq!(approvals.len(), 1, "no second approval");
    assert!(audit.iter().any(|e| e == "correction_link_rejected"));
}

#[test]
fn correction_link_to_different_tool_is_rejected_and_blocks() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let (report, approvals, audit) = run_mcp_route_sequence(&[
        (
            "mcp-publish-fail",
            "publish",
            r#"{"isError":true,"content":[{"type":"text","text":"invalid format"}]}"#,
            None,
        ),
        (
            "mcp-inspect-ok",
            "inspect",
            r#"{"isError":false,"content":[{"type":"text","text":"{\"visible\":[]}"}]}"#,
            Some(0),
        ),
    ]);
    assert!(approvals[1].payload.get("corrects").is_none());
    assert!(audit.iter().any(|e| e == "correction_link_rejected"));
    assert!(
        matches!(report.stop, StopReason::VerificationBlocked(_)),
        "expected VerificationBlocked, got {:?}",
        report.stop
    );
}

#[test]
fn identical_correction_resubmission_is_deduplicated() {
    use hatch_policy::{ApprovalStatus, Gatekeeper, PolicyConfig};
    use hatch_tools::{route_action, RouteOutcome};

    let db = hatch_store::Db::open_in_memory().unwrap();
    let exec = ExecutorRegistry::new().with(Arc::new(StubMcpExec));
    let gate = Gatekeeper::new(PolicyConfig::default());
    let queue = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let route = |key: &str, mut payload: Value, at| {
        let req = mcp_request(&db, &mut payload);
        route_action(
            &db,
            &gate,
            &exec,
            &req,
            NewApproval {
                idempotency_key: key.into(),
                kind: "mcp_call".into(),
                class: ActionClass::ThirdPartyCall,
                title: "MCP publish".into(),
                preview: "MCP publish".into(),
                payload,
                reasons: vec![],
                origin: "chat:mcp-dedup".into(),
                turn_id: String::new(),
                ttl: chrono::Duration::hours(1),
            },
            &at,
        )
        .unwrap()
    };

    let failed_at = now - chrono::Duration::seconds(2);
    let RouteOutcome::Queued { id: failed, .. } = route(
        "mcp-bad",
        json!({
            "server": "registry",
            "tool": "publish",
            "arguments": {"date": "12/08"},
            "mock_receipt": r#"{"isError":true,"content":[{"type":"text","text":"invalid format"}]}"#,
        }),
        failed_at,
    ) else {
        panic!("first call should queue");
    };
    queue.decide(&failed, true, "", &failed_at).unwrap();
    execute_approved(&db, &exec, &failed, &failed_at).unwrap();

    let correction = json!({
        "server": "registry",
        "tool": "publish",
        "arguments": {"date": "2026-12-08"},
        "corrects": failed,
    });
    let fixed_at = now - chrono::Duration::seconds(1);
    let RouteOutcome::Queued { id: fixed, existed: false, .. } =
        route("mcp-fixed", correction.clone(), fixed_at)
    else {
        panic!("correction should queue as a new approval");
    };
    // The same correction again, while pending: the same approval.
    assert_eq!(
        route("mcp-fixed", correction.clone(), fixed_at),
        RouteOutcome::Queued {
            id: fixed.clone(),
            reasons: queue.get(&fixed).unwrap().reasons,
            existed: true,
        }
    );
    queue.decide(&fixed, true, "", &fixed_at).unwrap();
    execute_approved(&db, &exec, &fixed, &fixed_at).unwrap();
    // And after it succeeded: already handled, never executed twice.
    assert_eq!(
        route("mcp-fixed", correction, now),
        RouteOutcome::AlreadyHandled {
            id: fixed.clone(),
            status: ApprovalStatus::Executed,
        }
    );
    let chain: Vec<_> = queue
        .list(None)
        .unwrap()
        .into_iter()
        .filter(|a| a.idempotency_key.starts_with("mcp-bad"))
        .map(|a| a.id)
        .collect();
    assert_eq!(chain.len(), 2, "one failed call and one correction: {chain:?}");
}

#[test]
fn resumed_approval_without_direct_writes_still_runs_contract_grader() {
    use hatch_policy::{Autonomy, Gatekeeper, PolicyConfig};
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_SEMANTIC_VERIFICATION", "1");
    std::env::remove_var("HATCH_ACCEPTANCE_ENFORCE");
    let h = harness(true);
    let mut policy = PolicyConfig::default();
    policy.set(ActionClass::FetchWeb, Autonomy::Draft);
    let gate = Gatekeeper::new(policy);
    let (router, seen) = scripted("pass");
    let agent = hatch_agent::Agent {
        db: &h.db, router: &router, tools: &h.tools, executors: &h.exec, gate: &gate,
        config: AgentConfig {
            completeness_check: false,
            yield_on_approval: true,
            verification_remediation: true,
            acceptance: vec![nl("nl-1", "回答引用了页面来源")],
            ..Default::default()
        },
    };
    let now = hatch_core::time::now();
    let sid = hatch_agent::SessionStore::new(&h.db).create("task", &now).unwrap();
    let mut task = hatch_agent::TaskEvidence::default();
    let goal = "打开页面看看会议在哪";
    let first = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
    assert_eq!(first.stop, StopReason::AwaitingApproval);
    let id = &first.approvals[0];
    ApprovalQueue::new(&h.db).decide(id, true, "test", &now).unwrap();
    execute_approved(&h.db, &h.exec, id, &now).unwrap();
    let report = agent.run_task_turn(&sid, "继续", &now, Default::default(), &mut task).unwrap();
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    assert_eq!(l3_report(&report).shadow(), Verdict::Pass);
    let data = grader_payload(&seen);
    assert_eq!(data["goal"], goal);
    assert_eq!(data["evidence"][0]["id"], *id);
}
