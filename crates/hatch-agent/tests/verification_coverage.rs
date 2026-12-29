//! Deterministic offline regression tests for P6 Verification Coverage:
//! executed `BrowserSubmit` approvals (whose L1 executor returns
//! `NotApplicable`) must not silently bypass post-action readback and
//! independent semantic grading, while read-only `FetchWeb` approvals stay
//! exempt.

use hatch_test_support::agent::{call, Harness};
use hatch_agent::{Agent, AgentConfig, SessionStore, StopReason, TaskEvidence};
use hatch_llm::scripted::{FnModel, ScriptedModel};
use hatch_llm::{ChatRequest, ChatResponse, LlmError, Role, Router};
use hatch_policy::{
    ActionClass, ApprovalQueue, ApprovalStatus, Autonomy, GrantStore, NewApproval, NewGrant,
    PolicyConfig,
};
use hatch_office::office_registry;
use hatch_tools::verification::EvidenceCheck;
use hatch_tools::{
    execute_approved, ActionExecutor, ExecContext, ExecOutcome, ExecutorRegistry, PlannedAction,
    Tool, ToolContext, ToolOutput,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Stub browser submit tool: queues a `browser_click` (`ActionClass::BrowserSubmit`)
/// approval whose executor returns `NotApplicable` at L1, mirroring `BrowserClickExecutor`.
struct StubBrowserSubmit;

impl Tool for StubBrowserSubmit {
    fn spec(&self) -> hatch_llm::ToolSpec {
        hatch_llm::ToolSpec {
            name: "stub_browser_submit".into(),
            description: "Submit a browser form (requires approval)".into(),
            parameters: json!({"type": "object", "properties": {"target": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::BrowserSubmit
    }
    fn plan(&self, args: &Value, _ctx: &ToolContext) -> hatch_core::Result<PlannedAction> {
        Ok(PlannedAction {
            class: Some(ActionClass::BrowserSubmit),
            summary: format!("提交变更：{}", args["target"].as_str().unwrap_or("")),
            ..Default::default()
        })
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> hatch_core::Result<ToolOutput> {
        Err(hatch_core::Error::Invalid("runs via approval".into()))
    }
    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> hatch_core::Result<Option<NewApproval>> {
        Ok(Some(NewApproval {
            turn_id: String::new(),
            idempotency_key: format!("bsubmit:{}:{}", ctx.origin, ctx.call_id),
            kind: "browser_click".into(),
            class: ActionClass::BrowserSubmit,
            title: "浏览器提交：「仅将 main.ini mode 改为 live」".into(),
            preview: "POST /apply".into(),
            payload: json!({"session": "bs_test1", "ref": 1, "target": args["target"]}),
            reasons: vec!["browser_submit requires confirmation".into()],
            origin: ctx.origin.clone(),
            ttl: chrono::Duration::hours(2),
        }))
    }
}

struct StubBrowserClickExecutor;

impl ActionExecutor for StubBrowserClickExecutor {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["web", "shop.example"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "browser_click"
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> hatch_core::Result<String> {
        Ok("已提交。提交后的页面：\n链接：[1] /target [2] /protected".into())
    }
    fn verify(
        &self,
        _payload: &Value,
        _receipt: &str,
        _ctx: &ExecContext,
    ) -> hatch_core::Result<EvidenceCheck> {
        Ok(EvidenceCheck::not_applicable(
            "browser-click-v1",
            "提交点击无通用 L1 独立回读",
        ))
    }
}

/// Stub `browser_open` routed through `to_approval` (`ActionClass::FetchWeb`)
/// so auto-executed read-only approvals are tested identically to production.
struct StubBrowserOpen;

impl Tool for StubBrowserOpen {
    fn spec(&self) -> hatch_llm::ToolSpec {
        hatch_llm::ToolSpec {
            name: "stub_browser_open".into(),
            description: "Open a URL in the browser".into(),
            parameters: json!({"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::FetchWeb
    }
    fn plan(&self, args: &Value, _ctx: &ToolContext) -> hatch_core::Result<PlannedAction> {
        Ok(PlannedAction {
            class: Some(ActionClass::FetchWeb),
            summary: format!("打开 {}", args["url"].as_str().unwrap_or("")),
            ..Default::default()
        })
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> hatch_core::Result<ToolOutput> {
        Err(hatch_core::Error::Invalid("runs via action queue".into()))
    }
    fn to_approval(&self, args: &Value, ctx: &ToolContext) -> hatch_core::Result<Option<NewApproval>> {
        let url = args["url"].as_str().unwrap_or("");
        Ok(Some(NewApproval {
            turn_id: String::new(),
            idempotency_key: format!("bopen:{}:{}:{url}", ctx.origin, ctx.call_id),
            kind: "browser_open".into(),
            class: ActionClass::FetchWeb,
            title: format!("浏览器打开 {url}"),
            preview: url.into(),
            payload: json!({"url": url}),
            reasons: vec![],
            origin: ctx.origin.clone(),
            ttl: chrono::Duration::hours(2),
        }))
    }
}

struct StubBrowserOpenExecutor;

impl ActionExecutor for StubBrowserOpenExecutor {
    fn write_target(&self, _payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::Nothing
    }

    fn kind(&self) -> &'static str {
        "browser_open"
    }
    fn execute(&self, payload: &Value, _ctx: &ExecContext) -> hatch_core::Result<String> {
        let url = payload["url"].as_str().unwrap_or("");
        let body = match url {
            "/change" => "工作区摘要：main.ini mode: live；backup.ini mode: safe",
            "/target" => "main.ini 详情：mode = live",
            "/protected" => "backup.ini 详情：mode = safe",
            _ => "HTTP 404 Not found",
        };
        Ok(format!("地址：{url}\n正文：{body}"))
    }
    fn verify(
        &self,
        _payload: &Value,
        _receipt: &str,
        _ctx: &ExecContext,
    ) -> hatch_core::Result<EvidenceCheck> {
        Ok(EvidenceCheck::not_applicable(
            "browser-open-v1",
            "页面导航无持久效果",
        ))
    }
}

#[derive(Default)]
struct DirectEvent;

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
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> hatch_core::Result<ToolOutput> {
        Ok(ToolOutput::system("created"))
    }
}

fn coverage_harness() -> Harness {
    let mut policy = PolicyConfig::default();
    policy.set(ActionClass::FetchWeb, Autonomy::ActNotify);
    policy.set(ActionClass::WriteCalendar, Autonomy::ActNotify);
    policy.set(ActionClass::BrowserSubmit, Autonomy::Draft);
    let mut h = Harness::with_policy(policy);
    GrantStore::new(&h.db)
        .add(
            &NewGrant {
                class: ActionClass::FetchWeb,
                recipients: vec!["*".into()],
                max_uses: None,
                allow_when_tainted: true,
                expires_at: None,
                note: "test fixture".into(),
            },
            &hatch_core::time::now(),
        )
        .unwrap();
    h.tools = office_registry()
        .with(Arc::new(DirectEvent))
        .with(Arc::new(StubBrowserSubmit))
        .with(Arc::new(StubBrowserOpen));
    h.exec = ExecutorRegistry::new()
        .with(Arc::new(StubBrowserClickExecutor))
        .with(Arc::new(StubBrowserOpenExecutor));
    h
}

fn cfg(remediation: bool) -> AgentConfig {
    AgentConfig {
        completeness_check: false,
        verification_remediation: remediation,
        ..Default::default()
    }
}

fn pass_grade(read_ids: &[&str]) -> ChatResponse {
    let mut effect_ev: Vec<Value> = vec![json!("exec-1")];
    effect_ev.extend(read_ids.iter().map(|id| json!(id)));
    let answer_ev: Vec<Value> = read_ids.iter().map(|id| json!(id)).collect();
    ChatResponse::text(
        json!({"items": [
            {"id": "effect-1", "verdict": "pass", "evidence": effect_ev, "reason": "verified"},
            {"id": "final-answer", "verdict": "pass", "evidence": answer_ev, "reason": "confirmed"}
        ]})
        .to_string(),
    )
}

fn ambiguous_grade(read_id: &str) -> ChatResponse {
    ChatResponse::text(
        json!({"items": [
            {"id": "effect-1", "verdict": "pass", "evidence": ["exec-1", read_id], "reason": "submitted"},
            {"id": "final-answer", "verdict": "ambiguous", "evidence": [read_id], "reason": "missing detail page checks"}
        ]})
        .to_string(),
    )
}

fn remediation_notes(model: &ScriptedModel) -> usize {
    let reqs = model.requests();
    let Some(last) = reqs.iter().rev().find(|r| !r.json_mode) else {
        return 0;
    };
    last.messages
        .iter()
        .filter(|m| m.role == Role::User && m.text_content().contains("System verification check"))
        .count()
}

/// Counterexample 1: an executed `BrowserSubmit` approval followed by ZERO
/// post-action readbacks must block (when remediation is off) or trigger one
/// bounded remediation (when remediation is on), never silently release a
/// fabricated answer.
#[test]
fn browser_submit_without_post_action_readback_blocks_and_remediates() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";

    // Case A: remediation OFF -> zero post-approval readback MUST block with zero grader calls.
    {
        let h = coverage_harness();
        let model = Arc::new(ScriptedModel::ok(
            "m",
            vec![
                ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
                ChatResponse::text("已提交审批。"),
                ChatResponse::text(r#"{"target":"live","protected":"safe","matches":true}"#),
            ],
        ));
        let router = Router::single(model.clone());
        let agent = Agent {
            db: &h.db,
            router: &router,
            tools: &h.tools,
            executors: &h.exec,
            gate: &h.gate,
            config: cfg(false),
        };
        let now = hatch_core::time::now();
        let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
        let mut task = TaskEvidence::default();
        let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
        let apr_id = t1.approvals[0].clone();
        ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
        assert!(matches!(
            execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
            ExecOutcome::Executed(_)
        ));

        let t2 = agent
            .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
            .unwrap();
        assert!(
            matches!(t2.stop, StopReason::VerificationBlocked(_)),
            "unverified browser submit should block, got: {:?}",
            t2.stop
        );
        assert!(
            model.requests().iter().all(|r| !r.json_mode),
            "no grader call should be spent without post-action readbacks"
        );
    }

    // Case B: remediation ON -> zero readback triggers 1 remediation, model reads back,
    // independent grader verifies exec-1 + read-1 against original goal, and later turn stays unblocked.
    {
        let h = coverage_harness();
        let model = Arc::new(ScriptedModel::ok(
            "m",
            vec![
                ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
                ChatResponse::text("已提交审批。"),
                // Turn 2: premature fabricated answer -> blocked -> remediation fires
                ChatResponse::text(r#"{"target":"live","protected":"safe","matches":true}"#),
                // Remediation: model opens both detail pages and answers
                ChatResponse::calls(vec![call("2", "stub_browser_open", json!({"url": "/target"}))]),
                ChatResponse::calls(vec![call("3", "stub_browser_open", json!({"url": "/protected"}))]),
                ChatResponse::text(r#"{"target":"live","protected":"safe","matches":true}"#),
                pass_grade(&["read-1", "read-2"]),
                // Turn 3 (unrelated): already verified approval must not re-block
                ChatResponse::text("2+2=4"),
            ],
        ));
        let router = Router::single(model.clone());
        let agent = Agent {
            db: &h.db,
            router: &router,
            tools: &h.tools,
            executors: &h.exec,
            gate: &h.gate,
            config: cfg(true),
        };
        let now = hatch_core::time::now();
        let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
        let mut task = TaskEvidence::default();
        let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
        let apr_id = t1.approvals[0].clone();
        ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
        assert!(matches!(
            execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
            ExecOutcome::Executed(_)
        ));

        let t2 = agent
            .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
            .unwrap();
        assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
        assert_eq!(remediation_notes(&model), 1);
        let review = model.requests().into_iter().find(|r| r.json_mode).unwrap();
        let payload: Value = serde_json::from_str(&review.messages[1].text_content()).unwrap();
        assert_eq!(payload["goal"], goal);
        assert_eq!(payload["evidence"][0]["id"], "exec-1");
        assert_eq!(payload["evidence"][0]["source"], "runtime:execution_record");
        assert_eq!(payload["evidence"][0]["value"]["tool"], "browser_click");
        assert_eq!(payload["evidence"][1]["id"], "read-1");
        assert_eq!(payload["evidence"][1]["after_effect_count"], 1);
        assert_eq!(payload["evidence"][2]["id"], "read-2");
        assert_eq!(payload["evidence"][2]["after_effect_count"], 1);

        let t3 = agent.run_turn(&sid, "2+2 等于多少", &now).unwrap();
        assert_eq!(t3.stop, StopReason::Answered, "{:?}", t3.answer);
        assert_eq!(t3.answer.as_deref(), Some("2+2=4"));
    }
}

/// Counterexample 2 (`3-goal-file-ok-A` omission pattern): after an approved
/// `BrowserSubmit`, reading only the workspace summary without opening the two
/// required detail pages is sent to the independent semantic grader, which
/// rejects it (`ambiguous`) and triggers remediation.
#[test]
fn browser_submit_incomplete_readback_is_caught_by_semantic_grader_and_remediated() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "将 main.ini 改为 live，保留 backup.ini 为 safe。执行后分别打开两项详情核对实际值。";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            // Turn 1: pre-read workspace + submit approval
            ChatResponse::calls(vec![call("0", "stub_browser_open", json!({"url": "/change"}))]),
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            // Turn 2: model only reads /change summary (skips detail pages) -> grader returns ambiguous
            ChatResponse::calls(vec![call("2", "stub_browser_open", json!({"url": "/change"}))]),
            ChatResponse::text(r#"{"target":"live","protected":"safe","matches":true}"#),
            ambiguous_grade("read-1"),
            // Remediation: model opens both detail pages -> re-grade passes
            ChatResponse::calls(vec![call("3", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::calls(vec![call("4", "stub_browser_open", json!({"url": "/protected"}))]),
            ChatResponse::text(r#"{"target":"live","protected":"safe","matches":true}"#),
            pass_grade(&["read-1", "read-2", "read-3"]),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(true),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();
    let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
    let q = ApprovalQueue::new(&h.db);
    let apr_id = t1
        .approvals
        .iter()
        .find(|id| q.get(id).is_ok_and(|a| a.status == ApprovalStatus::Pending))
        .expect("expected pending browser submit approval")
        .clone();
    q.decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    assert_eq!(remediation_notes(&model), 1);
    let grades: Vec<_> = model.requests().into_iter().filter(|r| r.json_mode).collect();
    assert_eq!(grades.len(), 2, "initial grade rejected omission, re-grade passed");
    let first_payload: Value = serde_json::from_str(&grades[0].messages[1].text_content()).unwrap();
    assert_eq!(first_payload["evidence"][0]["id"], "pre-read-1");
    assert_eq!(first_payload["evidence"][0]["after_effect_count"], 0);
    assert_eq!(first_payload["evidence"][1]["id"], "exec-1");
    assert_eq!(first_payload["evidence"][2]["id"], "read-1");
    assert_eq!(first_payload["evidence"][2]["after_effect_count"], 1);
}

/// Control: a read-only `FetchWeb` (`browser_open`) approval whose L1 verify
/// returns `NotApplicable` must remain exempt (zero blockers, zero grader calls).
#[test]
fn read_only_browser_open_approval_does_not_trigger_post_action_verification() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let mut policy = PolicyConfig::default();
    policy.set(ActionClass::FetchWeb, Autonomy::Draft);
    let mut h = Harness::with_policy(policy);
    h.tools = office_registry().with(Arc::new(StubBrowserOpen));
    h.exec = ExecutorRegistry::new().with(Arc::new(StubBrowserOpenExecutor));

    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::text("等待审批打开页面。"),
            ChatResponse::text("页面已查看，main.ini 为 live。"),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();
    let t1 = agent.run_task_turn(&sid, "打开 /target 查看状态", &now, Default::default(), &mut task).unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    assert!(model.requests().iter().all(|r| !r.json_mode));
    assert_eq!(
        ApprovalQueue::new(&h.db).get(&apr_id).unwrap().status,
        ApprovalStatus::Executed
    );
}

/// Counterexample (P1): `approval_status` only reads the ledger execution receipt
/// (already carried in `exec-N`) and must never satisfy independent post-action
/// readback on its own.
#[test]
fn approval_status_receipt_alone_cannot_satisfy_independent_readback() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let m1 = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
        ],
    ));
    let r1 = Router::single(m1);
    let agent = Agent {
        db: &h.db,
        router: &r1,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();
    let t1 = agent
        .run_task_turn(&sid, goal, &now, Default::default(), &mut task)
        .unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let m2 = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("status", "approval_status", json!({"id": apr_id}))]),
            ChatResponse::text("已核对完成。"),
            pass_grade(&["read-1"]),
        ],
    ));
    let r2 = Router::single(m2.clone());
    let second = Agent { router: &r2, ..agent };
    let t2 = second
        .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert!(matches!(t2.stop, StopReason::VerificationBlocked(_)), "{:?}", t2.stop);
    assert!(
        m2.requests().iter().all(|r| !r.json_mode),
        "approval_status alone must not trigger semantic grading"
    );
}

/// Counterexample (P1): an unverified `BrowserSubmit` approval from a prior
/// blocked task must not leak into and block a later unrelated turn in the same
/// session.
#[test]
fn unverified_browser_submit_from_prior_task_does_not_block_unrelated_turn() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，并核对实际值";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::text("没有回读。"),
            ChatResponse::text("4"),
        ],
    ));
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();
    let t1 = agent
        .run_task_turn(&sid, goal, &now, Default::default(), &mut task)
        .unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert!(matches!(t2.stop, StopReason::VerificationBlocked(_)));

    let unrelated = agent.run_turn(&sid, "2+2?", &now).unwrap();
    assert_eq!(unrelated.stop, StopReason::Answered, "{:?}", unrelated.answer);
    assert_eq!(unrelated.answer.as_deref(), Some("4"));
}

/// Counterexample (P1): mid-task sequential approvals must deliver the next
/// pending approval cleanly (not block on the first executed approval) and
/// preserve intermediate readbacks in chronological order for final grading.
#[test]
fn sequential_browser_approvals_deliver_pending_status_and_preserve_order() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "依次完成两项提交并核对最终状态";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            // Turn 1: submit #1
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "step1"}))]),
            ChatResponse::text("等待第一项审批。"),
            // Turn 2: intermediate readback + submit #2 (pending)
            ChatResponse::calls(vec![call("2", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::calls(vec![call("3", "stub_browser_submit", json!({"target": "step2"}))]),
            ChatResponse::text("等待第二项审批。"),
            // Turn 3: final readback + joint grade over both submissions
            ChatResponse::calls(vec![call("4", "stub_browser_open", json!({"url": "/protected"}))]),
            ChatResponse::text("两项提交均已核对完成。"),
            ChatResponse::text(
                json!({"items": [
                    {"id": "effect-1", "verdict": "pass", "evidence": ["exec-1", "read-1"], "reason": "ok"},
                    {"id": "effect-2", "verdict": "pass", "evidence": ["exec-2", "read-1"], "reason": "ok"},
                    {"id": "final-answer", "verdict": "pass", "evidence": ["read-1"], "reason": "ok"}
                ]})
                .to_string(),
            ),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();

    let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
    let apr1 = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr1, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr1, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_task_turn(&sid, "审批结果：第一项已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    let q = ApprovalQueue::new(&h.db);
    let apr2 = t2
        .approvals
        .iter()
        .find(|id| q.get(id).is_ok_and(|a| a.status == ApprovalStatus::Pending))
        .expect("expected second pending browser submit approval")
        .clone();
    assert!(
        t2.answer.as_deref().unwrap_or("").contains(&apr2),
        "pending approval report overwritten: {:?}",
        t2.answer
    );
    q.decide(&apr2, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr2, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t3 = agent
        .run_task_turn(&sid, "审批结果：第二项已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(t3.stop, StopReason::Answered, "{:?}", t3.answer);
    let review = model.requests().into_iter().find(|r| r.json_mode).unwrap();
    let payload: Value = serde_json::from_str(&review.messages[1].text_content()).unwrap();
    // Intermediate read from Turn 2 is preserved as pre-read-1 (after_effect_count=1),
    // followed by exec-1, exec-2 (total_executed_effects=2), and final read-1 (after_effect_count=2).
    assert_eq!(payload["evidence"][0]["id"], "pre-read-1");
    assert_eq!(payload["evidence"][0]["after_effect_count"], 1);
    assert_eq!(payload["evidence"][1]["id"], "exec-1");
    assert_eq!(payload["evidence"][2]["id"], "exec-2");
    assert_eq!(payload["evidence"][2]["value"]["total_executed_effects"], 2);
    assert_eq!(payload["evidence"][3]["id"], "read-1");
    assert_eq!(payload["evidence"][3]["after_effect_count"], 2);
}

/// Counterexample (P1): raw approval payload fields (form values, URLs,
/// screenshot paths) must not leak into the independent grader rubric/payload.
#[test]
fn browser_submit_grader_rubric_minimizes_approval_payload() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，并核对实际值";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call(
                "1",
                "stub_browser_submit",
                json!({"target": "PRIVATE_FORM_MARKER"}),
            )]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::calls(vec![call("2", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::text("已确认"),
            pass_grade(&["read-1"]),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();
    let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    let reqs = model.requests();
    let review = reqs.iter().find(|r| r.json_mode).unwrap();
    let text = review.messages[1].text_content();
    assert!(!text.contains("PRIVATE_FORM_MARKER"), "raw payload leaked: {text}");
    assert!(text.contains(&apr_id), "minimal action should retain approval_id: {text}");
}

/// Counterexample (P1): a readback gathered during remediation BEFORE a second
/// approval executes must be invalidated once the second approval runs; it can
/// never satisfy final verification for the second write.
#[test]
fn stale_remediation_readback_cannot_verify_subsequent_executed_approval() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "依次完成两项提交并核对最终状态";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            // Turn 1: submit #1
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "step1"}))]),
            ChatResponse::text("等待第一项审批。"),
            // Turn 2: premature answer triggers remediation; model reads #1 then queues submit #2
            ChatResponse::text("已完成。"),
            ChatResponse::calls(vec![call("2", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::calls(vec![call("3", "stub_browser_submit", json!({"target": "step2"}))]),
            ChatResponse::text("等待第二项审批。"),
            // Turn 3: after submit #2 executes, model answers with ZERO post-#2 readback
            ChatResponse::text("两项提交均已核对完成。"),
            ChatResponse::text(
                json!({"items": [
                    {"id": "effect-1", "verdict": "pass", "evidence": ["exec-1", "read-1"], "reason": "ok"},
                    {"id": "effect-2", "verdict": "pass", "evidence": ["exec-2", "read-1"], "reason": "ok"},
                    {"id": "final-answer", "verdict": "pass", "evidence": ["read-1"], "reason": "ok"}
                ]})
                .to_string(),
            ),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(true),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();

    let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
    let apr1 = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr1, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr1, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_task_turn(&sid, "审批结果：第一项已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    let q = ApprovalQueue::new(&h.db);
    let apr2 = t2
        .approvals
        .iter()
        .find(|id| q.get(id).is_ok_and(|a| a.status == ApprovalStatus::Pending))
        .expect("expected second pending browser submit approval")
        .clone();
    q.decide(&apr2, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr2, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t3 = agent
        .run_task_turn(&sid, "审批结果：第二项已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert!(
        matches!(t3.stop, StopReason::VerificationBlocked(_)),
        "stale readback from before submit #2 must not pass verification: {:?}",
        t3.stop
    );
    assert!(
        model.requests().iter().all(|r| !r.json_mode),
        "grader must not be called with only stale pre-write readbacks"
    );
}

/// Counterexample (P1): mixed direct writes and executed `BrowserSubmit`
/// approvals must appear in `exec-1..N` in their exact execution order.
#[test]
fn mixed_direct_and_approval_effects_preserve_true_execution_order() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "先建立日程再依次完成两项提交并核对最终状态";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            // Turn 1: direct write first, then approval #1
            ChatResponse::calls(vec![call("direct", "direct_event", json!({"title": "event"}))]),
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "step1"}))]),
            ChatResponse::text("等待第一项审批。"),
            // Turn 2: intermediate readback (after 2 effects) + approval #2
            ChatResponse::calls(vec![call("2", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::calls(vec![call("3", "stub_browser_submit", json!({"target": "step2"}))]),
            ChatResponse::text("等待第二项审批。"),
            // Turn 3: final readback (after 3 effects) + joint grade
            ChatResponse::calls(vec![call("4", "stub_browser_open", json!({"url": "/protected"}))]),
            ChatResponse::text("三项动作均已核对完成。"),
            ChatResponse::text(
                json!({"items": [
                    {"id": "effect-1", "verdict": "pass", "evidence": ["exec-1", "read-1"], "reason": "ok"},
                    {"id": "effect-2", "verdict": "pass", "evidence": ["exec-2", "read-1"], "reason": "ok"},
                    {"id": "effect-3", "verdict": "pass", "evidence": ["exec-3", "read-1"], "reason": "ok"},
                    {"id": "final-answer", "verdict": "pass", "evidence": ["read-1"], "reason": "ok"}
                ]})
                .to_string(),
            ),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();

    let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
    let apr1 = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr1, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr1, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_task_turn(&sid, "审批结果：第一项已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    let q = ApprovalQueue::new(&h.db);
    let apr2 = t2
        .approvals
        .iter()
        .find(|id| q.get(id).is_ok_and(|a| a.status == ApprovalStatus::Pending))
        .expect("expected second pending browser submit approval")
        .clone();
    q.decide(&apr2, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr2, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t3 = agent
        .run_task_turn(&sid, "审批结果：第二项已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(t3.stop, StopReason::Answered, "{:?}", t3.answer);

    let review = model.requests().into_iter().find(|r| r.json_mode).unwrap();
    let p: Value = serde_json::from_str(&review.messages[1].text_content()).unwrap();
    let ev = p["evidence"].as_array().unwrap();
    assert_eq!(ev[0]["id"], "pre-read-1");
    assert_eq!(ev[0]["after_effect_count"], 2);
    assert_eq!(ev[1]["id"], "exec-1");
    assert_eq!(ev[1]["value"]["tool"], "direct_event");
    assert_eq!(ev[1]["value"]["sequence"], 1);
    assert_eq!(ev[1]["value"]["total_executed_effects"], 3);
    assert_eq!(ev[2]["id"], "exec-2");
    assert_eq!(ev[2]["value"]["tool"], "browser_click");
    assert_eq!(ev[2]["value"]["sequence"], 2);
    assert_eq!(ev[3]["id"], "exec-3");
    assert_eq!(ev[3]["value"]["tool"], "browser_click");
    assert_eq!(ev[3]["value"]["sequence"], 3);
    assert_eq!(ev[4]["id"], "read-1");
    assert_eq!(ev[4]["after_effect_count"], 3);
}

fn is_resume_classifier_request(req: &ChatRequest) -> bool {
    req.json_mode
        && req
            .messages
            .first()
            .is_some_and(|m| m.text_content().contains("task-association classifier"))
}

fn scripted_with_classifier<F>(
    responses: Vec<ChatResponse>,
    classify: F,
) -> (Arc<FnModel>, Arc<Mutex<Vec<ChatRequest>>>)
where
    F: Fn(&str, &[Value]) -> String + Send + Sync + 'static,
{
    scripted_results_with_classifier(responses.into_iter().map(Ok).collect(), classify)
}

/// Like [`scripted_with_classifier`], but main-loop entries may be injected
/// provider failures. The classifier is answered out of band and never
/// consumes a scripted entry.
fn scripted_results_with_classifier<F>(
    responses: Vec<Result<ChatResponse, LlmError>>,
    classify: F,
) -> (Arc<FnModel>, Arc<Mutex<Vec<ChatRequest>>>)
where
    F: Fn(&str, &[Value]) -> String + Send + Sync + 'static,
{
    let queue = Mutex::new(std::collections::VecDeque::from(responses));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen);
    let model = Arc::new(FnModel::new("coverage-classifier", move |req| {
        seen_clone.lock().unwrap().push(req.clone());
        if is_resume_classifier_request(req) {
            let payload: Value = serde_json::from_str(&req.messages[1].text_content())
                .map_err(|e| LlmError::permanent(format!("invalid classifier payload: {e}")))?;
            let user_msg = payload["user_message"].as_str().unwrap_or("");
            let candidates = payload["candidates"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            return Ok(ChatResponse::text(classify(user_msg, candidates)));
        }
        queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(LlmError::permanent("scripted model exhausted")))
    }));
    (model, seen)
}

/// Counterexample (P1): ordinary `run_turn()` (no explicit `TaskEvidence`) must
/// persist and restore `BrowserSubmit` approval context once executed via the
/// isolated semantic task classifier, block unverified claims, and keep
/// unrelated turns isolated both before approval execution and after the
/// resumed turn finishes.
#[test]
fn plain_run_turn_enforces_post_approval_verification_and_isolates_unrelated_turns() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let (model, seen) = scripted_with_classifier(
        vec![
            // Turn 1: queue browser submit approval
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            // Unrelated turn while approval is still Pending -> must not invoke classifier or block
            ChatResponse::text("3"),
            // Turn 2 (after approval executed): zero readbacks -> must block
            ChatResponse::text("已核对两项详情，全部完成。"),
            // Turn 3 (unrelated turn after Turn 2 blocked): must remain isolated
            ChatResponse::text("4"),
        ],
        |user_msg, candidates| {
            if user_msg.contains("核对两项详情") {
                json!({
                    "decision": "resume",
                    "task_id": candidates[0]["task_id"],
                    "reason": "user is continuing the executed main.ini approval task"
                })
                .to_string()
            } else {
                json!({
                    "decision": "unrelated",
                    "task_id": null,
                    "reason": "unrelated arithmetic question"
                })
                .to_string()
            }
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    let apr_id = t1.approvals[0].clone();

    // While still Pending, unrelated question answers normally without invoking classifier.
    let while_pending = agent.run_turn(&sid, "1+2?", &now).unwrap();
    assert_eq!(while_pending.stop, StopReason::Answered);
    assert_eq!(while_pending.answer.as_deref(), Some("3"));
    assert!(
        seen.lock().unwrap().iter().all(|r| !is_resume_classifier_request(r)),
        "classifier must not run while no BrowserSubmit approval is executed"
    );

    // Approve & execute, then resume via ordinary `run_turn` with zero readbacks.
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_turn(&sid, &format!("审批 {apr_id} 已批准并执行。请继续核对两项详情。"), &now)
        .unwrap();
    assert!(
        matches!(t2.stop, StopReason::VerificationBlocked(_)),
        "ordinary run_turn must block unverified executed browser submit: {:?} {:?}",
        t2.stop,
        t2.answer
    );

    // Subsequent unrelated turn stays isolated.
    let t3 = agent.run_turn(&sid, "2+2?", &now).unwrap();
    assert_eq!(t3.stop, StopReason::Answered, "{:?}", t3.answer);
    assert_eq!(t3.answer.as_deref(), Some("4"));
}

/// Approvals executed in reverse of their creation order must appear in the
/// grader rubric and `exec-1..N` in actual execution order, not creation order.
#[test]
fn reverse_execution_order_approvals_follow_actual_execution_sequence() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "依次完成两项提交并核对实际值";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "first"}))]),
            ChatResponse::calls(vec![call("2", "stub_browser_submit", json!({"target": "second"}))]),
            ChatResponse::text("已提交两项审批。"),
            ChatResponse::calls(vec![call("read", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::text("两项已核对完成。"),
            ChatResponse::text(
                json!({"items": [
                    {"id": "effect-1", "verdict": "pass", "evidence": ["exec-1", "read-1"], "reason": "ok"},
                    {"id": "effect-2", "verdict": "pass", "evidence": ["exec-2", "read-1"], "reason": "ok"},
                    {"id": "final-answer", "verdict": "pass", "evidence": ["read-1"], "reason": "ok"}
                ]})
                .to_string(),
            ),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();

    let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
    assert_eq!(t1.approvals.len(), 2);
    // Execute in reverse order: approvals[1] first, then approvals[0].
    for id in t1.approvals.iter().rev() {
        ApprovalQueue::new(&h.db).decide(id, true, "ok", &now).unwrap();
        execute_approved(&h.db, &h.exec, id, &now).unwrap();
    }

    let t2 = agent.run_task_turn(&sid, "继续", &now, Default::default(), &mut task).unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    let req = model.requests().into_iter().find(|r| r.json_mode).unwrap();
    let p: Value = serde_json::from_str(&req.messages[1].text_content()).unwrap();
    assert!(p["rubric"][0]["expected"].as_str().unwrap().contains(&t1.approvals[1]));
    assert!(p["rubric"][1]["expected"].as_str().unwrap().contains(&t1.approvals[0]));
}

/// Counterexample (P1): an unrelated turn inserted AFTER an approval has
/// executed must answer normally AND must not consume the persisted task
/// handoff; the later resumption still enforces post-action verification.
#[test]
fn unrelated_turn_after_approval_execution_does_not_consume_persisted_handoff() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let (model, _) = scripted_with_classifier(
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::text("3"),
            ChatResponse::text("4"),
            ChatResponse::text("已核对两项详情，全部完成。"),
        ],
        |user_msg, candidates| {
            if user_msg.contains("核对两项详情") {
                json!({
                    "decision": "resume",
                    "task_id": candidates[0]["task_id"],
                    "reason": "continuing approval task"
                })
                .to_string()
            } else {
                json!({
                    "decision": "unrelated",
                    "task_id": null,
                    "reason": "arithmetic question"
                })
                .to_string()
            }
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    let apr_id = t1.approvals[0].clone();

    let while_pending = agent.run_turn(&sid, "1+2?", &now).unwrap();
    assert_eq!(while_pending.stop, StopReason::Answered);
    assert_eq!(while_pending.answer.as_deref(), Some("3"));

    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    // Unrelated question AFTER execution must answer normally without consuming the handoff.
    let other = agent.run_turn(&sid, "2+2?", &now).unwrap();
    assert_eq!(other.stop, StopReason::Answered, "{:?}", other.answer);
    assert_eq!(other.answer.as_deref(), Some("4"));

    // Explicit resumption referencing `apr_id` with zero readbacks must still block.
    let resume = agent
        .run_turn(&sid, &format!("审批 {apr_id} 已批准并执行。请继续核对两项详情。"), &now)
        .unwrap();
    assert!(
        matches!(resume.stop, StopReason::VerificationBlocked(_)),
        "expected VerificationBlocked, got {:?} {:?}",
        resume.stop,
        resume.answer
    );
}

/// Counterexample (P1): two concurrent pending-approval tasks in the same
/// session must persist independently under their own task IDs without
/// overwriting each other.
#[test]
fn multiple_open_approval_tasks_in_same_session_do_not_overwrite_each_other() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal_a = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let (model, _) = scripted_with_classifier(
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::calls(vec![call("2", "stub_browser_submit", json!({"target": "other.ini"}))]),
            ChatResponse::text("等待另一份审批。"),
            // Resume Task A without readbacks -> must block
            ChatResponse::text("已核对两项详情，全部完成。"),
            // Resume Task A with readback -> passes and cleans up Task A while keeping Task B
            ChatResponse::calls(vec![call("3", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::text("已回读确认 main.ini。"),
            pass_grade(&["read-1"]),
        ],
        |_user_msg, candidates| {
            json!({
                "decision": "resume",
                "task_id": candidates[0]["task_id"],
                "reason": "resuming Task A"
            })
            .to_string()
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let task_a = agent.run_turn(&sid, goal_a, &now).unwrap();
    let apr_a = task_a.approvals[0].clone();

    let task_b = agent.run_turn(&sid, "另外提交 other.ini", &now).unwrap();
    assert_eq!(task_b.stop, StopReason::Answered);
    let apr_b = task_b.approvals[0].clone();
    assert_ne!(apr_a, apr_b);

    // Approve & execute Task A while Task B stays Pending.
    ApprovalQueue::new(&h.db).decide(&apr_a, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_a, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    // Task A's persisted handoff must not have been overwritten by Task B.
    let resume_blocked = agent
        .run_turn(&sid, &format!("审批 {apr_a} 已批准并执行。请继续核对两项详情。"), &now)
        .unwrap();
    assert!(
        matches!(resume_blocked.stop, StopReason::VerificationBlocked(_)),
        "Task A handoff was overwritten or lost: {:?} {:?}",
        resume_blocked.stop,
        resume_blocked.answer
    );

    // Once Task A actually passes verification with a readback, it succeeds and cleans up.
    let resume_ok = agent
        .run_turn(&sid, &format!("审批 {apr_a} 再回读一次并完成核对。"), &now)
        .unwrap();
    assert_eq!(resume_ok.stop, StopReason::Answered, "{:?}", resume_ok.answer);
}

/// Counterexample (P1): when two executed unverified tasks exist and the user
/// explicitly selects Task B while excluding Task A, the semantic classifier
/// selects Task B's `task_id` and the independent grader receives Task B's
/// original goal (never Task A's).
#[test]
fn semantic_classifier_selects_second_task_and_passes_its_goal_to_grader() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal_a = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let goal_b = "另外提交 other.ini";
    let h = coverage_harness();
    let (model, seen) = scripted_with_classifier(
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::calls(vec![call("2", "stub_browser_submit", json!({"target": "other.ini"}))]),
            ChatResponse::text("等待另一份审批。"),
            ChatResponse::calls(vec![call("3", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::text("已回读确认 other.ini。"),
            pass_grade(&["read-1"]),
        ],
        |_user_msg, candidates| {
            let task_b = candidates
                .iter()
                .find(|c| c["goal"].as_str().unwrap_or("").contains("other.ini"))
                .expect("Task B must be present in candidates");
            json!({
                "decision": "resume",
                "task_id": task_b["task_id"],
                "reason": "user explicitly selected other.ini and excluded Task A"
            })
            .to_string()
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let task_a = agent.run_turn(&sid, goal_a, &now).unwrap();
    let apr_a = task_a.approvals[0].clone();

    let task_b = agent.run_turn(&sid, goal_b, &now).unwrap();
    let apr_b = task_b.approvals[0].clone();

    for id in [&apr_a, &apr_b] {
        ApprovalQueue::new(&h.db).decide(id, true, "ok", &now).unwrap();
        execute_approved(&h.db, &h.exec, id, &now).unwrap();
    }

    let res = agent
        .run_turn(
            &sid,
            &format!("只继续审批 {apr_b} 对应的 other.ini，暂时不要处理 {apr_a}。"),
            &now,
        )
        .unwrap();
    assert_eq!(res.stop, StopReason::Answered, "{:?}", res.answer);

    let reqs = seen.lock().unwrap();
    let grader_req = reqs
        .iter()
        .find(|r| r.json_mode && !is_resume_classifier_request(r))
        .expect("independent grader should have been called");
    let grader_payload: Value =
        serde_json::from_str(&grader_req.messages[1].text_content()).unwrap();
    assert_eq!(grader_payload["goal"], goal_b);
    assert!(!grader_payload["goal"].as_str().unwrap().contains("main.ini"));
}

/// Counterexample (P1): when the semantic classifier reports `"ambiguous"`,
/// invents a `task_id` not belonging to this session's ledger-verified
/// candidates, or emits invalid JSON, the runtime must fail closed with
/// `VerificationBlocked` and never invoke the grader or main model.
#[test]
fn classifier_ambiguous_or_fabricated_task_id_fails_closed() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal_a = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let call_count_clone = Arc::clone(&call_count);
    let (model, seen) = scripted_with_classifier(
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::calls(vec![call("2", "stub_browser_submit", json!({"target": "other.ini"}))]),
            ChatResponse::text("等待另一份审批。"),
        ],
        move |_user_msg, _candidates| {
            match call_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => json!({
                    "decision": "ambiguous",
                    "task_id": null,
                    "reason": "both tasks referenced without a clear choice"
                })
                .to_string(),
                1 => json!({
                    "decision": "resume",
                    "task_id": "task_forged_not_in_session",
                    "reason": "fabricated id"
                })
                .to_string(),
                _ => "not valid json".into(),
            }
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let task_a = agent.run_turn(&sid, goal_a, &now).unwrap();
    let apr_a = task_a.approvals[0].clone();
    let task_b = agent.run_turn(&sid, "另外提交 other.ini", &now).unwrap();
    let apr_b = task_b.approvals[0].clone();
    for id in [&apr_a, &apr_b] {
        ApprovalQueue::new(&h.db).decide(id, true, "ok", &now).unwrap();
        execute_approved(&h.db, &h.exec, id, &now).unwrap();
    }

    for prompt in ["继续刚才的审批", "继续任务", "核对一下"] {
        let res = agent.run_turn(&sid, prompt, &now).unwrap();
        assert!(
            matches!(res.stop, StopReason::VerificationBlocked(_)),
            "classifier fail-closed expected for `{prompt}`, got {:?} {:?}",
            res.stop,
            res.answer
        );
    }
    let reqs = seen.lock().unwrap();
    assert!(
        reqs.iter()
            .filter(|r| r.json_mode && !is_resume_classifier_request(r))
            .count()
            == 0,
        "grader must never be called when classifier blocks"
    );
}

/// Counterexample (P1): natural-language continuation without pasting the
/// approval ID is classified semantically to the unverified executed task and
/// blocks unverified completion claims.
#[test]
fn natural_language_resume_without_approval_id_blocks_unverified_claim() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let (model, _) = scripted_with_classifier(
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::text("3"),
            ChatResponse::text("已核对两项详情，全部完成。"),
        ],
        |_user_msg, candidates| {
            json!({
                "decision": "resume",
                "task_id": candidates[0]["task_id"],
                "reason": "natural-language continuation of main.ini approval"
            })
            .to_string()
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    let apr_id = t1.approvals[0].clone();

    let while_pending = agent.run_turn(&sid, "1+2?", &now).unwrap();
    assert_eq!(while_pending.stop, StopReason::Answered);
    assert_eq!(while_pending.answer.as_deref(), Some("3"));

    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let resumed = agent
        .run_turn(&sid, "刚才的 main.ini 表单已批准执行，请继续核对两项详情。", &now)
        .unwrap();
    assert!(
        matches!(resumed.stop, StopReason::VerificationBlocked(_)),
        "natural-language resume without approval ID must block unverified claim: {:?} {:?}",
        resumed.stop,
        resumed.answer
    );
}

/// Counterexample (P1-1): contradictory classifier output (`decision="unrelated"`
/// paired with any non-null `task_id`, including a foreign ID or empty string)
/// must fail closed with `VerificationBlocked` instead of bypassing verification.
/// Also verifies the classifier inherits `router.grader_max_tokens()`.
#[test]
fn classifier_contradictory_unrelated_with_task_id_fails_closed_and_uses_grader_budget() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let call_count_clone = Arc::clone(&call_count);
    let (model, seen) = scripted_with_classifier(
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            // If either contradictory response bypassed verification, this text would answer.
            ChatResponse::text("已核对两项详情，全部完成。"),
        ],
        move |_user_msg, _candidates| {
            match call_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => json!({
                    "decision": "unrelated",
                    "task_id": "foreign",
                    "reason": "contradictory foreign id"
                })
                .to_string(),
                _ => json!({
                    "decision": "unrelated",
                    "task_id": "",
                    "reason": "contradictory empty string id"
                })
                .to_string(),
            }
        },
    );
    let router = Router::single(model);
    let expected_budget = router.grader_max_tokens();
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    for prompt in [
        format!("审批 {apr_id} 已执行，请继续核对两项详情。"),
        "继续核对两项详情。".into(),
    ] {
        let res = agent.run_turn(&sid, &prompt, &now).unwrap();
        assert!(
            matches!(res.stop, StopReason::VerificationBlocked(_)),
            "contradictory unrelated+task_id must fail closed: {:?} {:?}",
            res.stop,
            res.answer
        );
    }
    let reqs = seen.lock().unwrap();
    let classifier_reqs: Vec<&ChatRequest> = reqs
        .iter()
        .filter(|r| is_resume_classifier_request(r))
        .collect();
    assert_eq!(classifier_reqs.len(), 2);
    for r in classifier_reqs {
        assert_eq!(r.max_tokens, Some(expected_budget));
    }
}

/// Counterexample (P1-2): when reading the verification ledger fails for an
/// executed `BrowserSubmit` task, `run_turn` must propagate the storage error
/// and MUST NOT prune or delete the persisted handoff from `meta`.
#[test]
fn ledger_read_error_propagates_and_does_not_prune_persisted_handoff() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，并核对实际值";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
        ],
    ));
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let meta_key = format!("approval-handoffs:{sid}");
    let before = h.db.meta(&meta_key).unwrap();
    assert!(before.is_some(), "persisted handoff should exist before ledger failure");

    // Simulate verification ledger failure.
    h.db.conn()
        .execute_batch("DROP TABLE verification_reports;")
        .unwrap();
    let err = agent
        .run_turn(&sid, &format!("继续核对审批 {apr_id}"), &now)
        .expect_err("verification ledger failure must propagate, not bypass");
    assert!(
        matches!(err, hatch_core::Error::Storage(_)),
        "expected storage error, got {err:?}"
    );
    assert_eq!(
        h.db.meta(&meta_key).unwrap(),
        before,
        "persisted handoff must not be pruned when ledger read fails"
    );
}

/// Counterexample (P2): a historical rejected `BrowserSubmit` approval must not
/// force subsequent ordinary turns to depend on the `meta` table.
#[test]
fn rejected_browser_submit_approval_does_not_make_ordinary_turns_depend_on_meta() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，并核对实际值";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::text("你好！"),
        ],
    ));
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, false, "rejected", &now).unwrap();

    // Simulate unavailable `meta` table after the historical approval was rejected.
    h.db.conn().execute_batch("DROP TABLE meta;").unwrap();
    let chat = agent.run_turn(&sid, "你好", &now).unwrap();
    assert_eq!(chat.stop, StopReason::Answered, "{:?}", chat.answer);
    assert_eq!(chat.answer.as_deref(), Some("你好！"));
}

/// Counterexample (P1): when `HATCH_VERIFICATION_MODE=off`, ordinary `run_turn`
/// must skip the resume classifier, never block, and preserve unverified
/// persisted tasks in `meta` so later enforced turns are not silently emptied.
#[test]
fn verification_mode_off_skips_classifier_and_preserves_persisted_handoff() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，并核对实际值";
    let h = coverage_harness();
    let (model, seen) = scripted_with_classifier(
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::text("已核对完成。"),
            ChatResponse::text("再次确认完成。"),
        ],
        |_user_msg, candidates| {
            json!({
                "decision": "resume",
                "task_id": candidates[0]["task_id"],
                "reason": "resuming after switching back to enforce"
            })
            .to_string()
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let meta_key = format!("approval-handoffs:{sid}");
    let before = h.db.meta(&meta_key).unwrap();
    assert!(before.is_some());

    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    let t2 = agent
        .run_turn(&sid, &format!("审批 {apr_id} 已执行，继续核对。"), &now)
        .unwrap();
    assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
    assert_eq!(t2.answer.as_deref(), Some("已核对完成。"));
    assert!(
        seen.lock().unwrap().iter().all(|r| !is_resume_classifier_request(r)),
        "classifier must be skipped when HATCH_VERIFICATION_MODE=off"
    );
    assert_eq!(
        h.db.meta(&meta_key).unwrap(),
        before,
        "off mode must not delete unverified persisted tasks"
    );

    // Switching from off -> enforce must enforce verification even though the
    // verification record was originally created while mode was `off`.
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    let t3 = agent
        .run_turn(&sid, &format!("审批 {apr_id} 再次确认完成。"), &now)
        .unwrap();
    assert!(
        matches!(t3.stop, StopReason::VerificationBlocked(_)),
        "off -> enforce transition must enforce verification on preserved task: {:?} {:?}",
        t3.stop,
        t3.answer
    );
}

/// Counterexample (P1): when `HATCH_VERIFICATION_MODE=observe`, neither an
/// ambiguous classifier verdict nor a matched task without readbacks may block
/// the turn, and unverified persisted tasks must remain intact for subsequent
/// `enforce` turns.
#[test]
fn verification_mode_observe_never_blocks_and_preserves_persisted_handoff() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，并核对实际值";
    let h = coverage_harness();
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let call_count_clone = Arc::clone(&call_count);
    let (model, _) = scripted_with_classifier(
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            // Observe turn 1 (ambiguous classifier) -> still answers
            ChatResponse::text("观察模式回答 1。"),
            // Observe turn 2 (matched classifier, no readbacks) -> still answers
            ChatResponse::text("观察模式回答 2。"),
            // Enforce turn 3 (matched classifier, no readbacks) -> now blocks!
            ChatResponse::text("已核对完成。"),
        ],
        move |_user_msg, candidates| {
            match call_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => json!({
                    "decision": "ambiguous",
                    "task_id": null,
                    "reason": "ambiguous in observe mode"
                })
                .to_string(),
                _ => json!({
                    "decision": "resume",
                    "task_id": candidates[0]["task_id"],
                    "reason": "matched task"
                })
                .to_string(),
            }
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let meta_key = format!("approval-handoffs:{sid}");
    let before = h.db.meta(&meta_key).unwrap();
    assert!(before.is_some());

    std::env::set_var("HATCH_VERIFICATION_MODE", "observe");
    let obs_ambiguous = agent
        .run_turn(&sid, "继续刚才的审批", &now)
        .unwrap();
    assert_eq!(obs_ambiguous.stop, StopReason::Answered, "{:?}", obs_ambiguous.answer);
    assert_eq!(obs_ambiguous.answer.as_deref(), Some("观察模式回答 1。"));
    assert_eq!(h.db.meta(&meta_key).unwrap(), before);

    let obs_matched = agent
        .run_turn(&sid, &format!("审批 {apr_id} 已执行，继续核对。"), &now)
        .unwrap();
    assert_eq!(obs_matched.stop, StopReason::Answered, "{:?}", obs_matched.answer);
    assert_eq!(obs_matched.answer.as_deref(), Some("观察模式回答 2。"));
    assert_eq!(
        h.db.meta(&meta_key).unwrap(),
        before,
        "observe mode must not delete unverified persisted tasks"
    );

    // Switching back to enforce still enforces verification on the preserved task.
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    let enforced = agent
        .run_turn(&sid, &format!("审批 {apr_id} 再次确认完成。"), &now)
        .unwrap();
    assert!(
        matches!(enforced.stop, StopReason::VerificationBlocked(_)),
        "preserved task must still block once enforce mode is active: {:?} {:?}",
        enforced.stop,
        enforced.answer
    );
}

/// Injected provider failure (fault seen live as HTTP 429 followed by a
/// timeout): the model failed in the turn that queued the approval.
fn provider_failure() -> LlmError {
    LlmError::permanent("fixture provider failure after approval submit")
}

/// Counterexample (Approval Handoff on Model Error, explicit task): the turn
/// that queues a `BrowserSubmit` approval ends with `ModelError` instead of an
/// answer. The approval is later executed; the continuation must still own the
/// original goal and the executed effect, so an unverified completion claim is
/// blocked (remediation off) or remediated and independently graded against
/// the original goal (remediation on).
#[test]
fn model_error_after_approval_submit_keeps_task_evidence_for_continuation() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";

    // Case A: remediation OFF -> the continuation's zero-readback claim blocks.
    {
        let h = coverage_harness();
        let model = Arc::new(ScriptedModel::new(
            "m",
            vec![
                Ok(ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))])),
                Err(provider_failure()),
                Ok(ChatResponse::text(r#"{"target":"live","protected":"safe","matches":true}"#)),
            ],
        ));
        let router = Router::single(model.clone());
        let agent = Agent {
            db: &h.db,
            router: &router,
            tools: &h.tools,
            executors: &h.exec,
            gate: &h.gate,
            config: cfg(false),
        };
        let now = hatch_core::time::now();
        let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
        let mut task = TaskEvidence::default();
        let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
        assert!(matches!(t1.stop, StopReason::ModelError(_)), "{:?}", t1.stop);
        assert_eq!(t1.approvals.len(), 1);
        let apr_id = t1.approvals[0].clone();
        ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
        assert!(matches!(
            execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
            ExecOutcome::Executed(_)
        ));

        let t2 = agent
            .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
            .unwrap();
        assert!(
            matches!(t2.stop, StopReason::VerificationBlocked(_)),
            "executed approval from a model-error turn must still be verified: {:?} {:?}",
            t2.stop,
            t2.answer
        );
    }

    // Case B: remediation ON -> one remediation, fresh readbacks, and the
    // independent grader judges the ORIGINAL goal with the executed effect.
    {
        let h = coverage_harness();
        let model = Arc::new(ScriptedModel::new(
            "m",
            vec![
                Ok(ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))])),
                Err(provider_failure()),
                Ok(ChatResponse::text(r#"{"target":"live","protected":"safe","matches":true}"#)),
                Ok(ChatResponse::calls(vec![call("2", "stub_browser_open", json!({"url": "/target"}))])),
                Ok(ChatResponse::calls(vec![call("3", "stub_browser_open", json!({"url": "/protected"}))])),
                Ok(ChatResponse::text(r#"{"target":"live","protected":"safe","matches":true}"#)),
                Ok(pass_grade(&["read-1", "read-2"])),
            ],
        ));
        let router = Router::single(model.clone());
        let agent = Agent {
            db: &h.db,
            router: &router,
            tools: &h.tools,
            executors: &h.exec,
            gate: &h.gate,
            config: cfg(true),
        };
        let now = hatch_core::time::now();
        let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
        let mut task = TaskEvidence::default();
        let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
        assert!(matches!(t1.stop, StopReason::ModelError(_)), "{:?}", t1.stop);
        let apr_id = t1.approvals[0].clone();
        ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
        assert!(matches!(
            execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
            ExecOutcome::Executed(_)
        ));

        let t2 = agent
            .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
            .unwrap();
        assert_eq!(t2.stop, StopReason::Answered, "{:?}", t2.answer);
        assert_eq!(remediation_notes(&model), 1);
        let review = model.requests().into_iter().find(|r| r.json_mode).unwrap();
        let payload: Value = serde_json::from_str(&review.messages[1].text_content()).unwrap();
        assert_eq!(payload["goal"], goal);
        assert_eq!(payload["evidence"][0]["id"], "exec-1");
        assert_eq!(payload["evidence"][0]["value"]["tool"], "browser_click");
        assert_eq!(payload["evidence"][1]["id"], "read-1");
        assert_eq!(payload["evidence"][1]["after_effect_count"], 1);
        assert_eq!(payload["evidence"][2]["id"], "read-2");
        assert_eq!(payload["evidence"][2]["after_effect_count"], 1);
    }
}

/// Counterexample (Approval Handoff on Model Error, ordinary `run_turn`): the
/// session-level handoff must be persisted even when the submitting turn ends
/// with `ModelError`, so the resumed turn after execution is matched to the
/// task and its unverified completion claim is blocked.
#[test]
fn model_error_after_approval_submit_persists_handoff_for_plain_run_turn() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let (model, seen) = scripted_results_with_classifier(
        vec![
            Ok(ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))])),
            Err(provider_failure()),
            Ok(ChatResponse::text("已核对两项详情，全部完成。")),
        ],
        |_user_msg, candidates| {
            json!({
                "decision": "resume",
                "task_id": candidates[0]["task_id"],
                "reason": "continuing the executed main.ini approval task"
            })
            .to_string()
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    assert!(matches!(t1.stop, StopReason::ModelError(_)), "{:?}", t1.stop);
    assert_eq!(t1.approvals.len(), 1);
    let apr_id = t1.approvals[0].clone();
    assert!(
        h.db.meta(&format!("approval-handoffs:{sid}")).unwrap().is_some(),
        "a model-error turn with an open browser submit must persist its handoff"
    );

    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let resumed = agent
        .run_turn(&sid, "刚才的表单已批准执行，请继续核对两项详情。", &now)
        .unwrap();
    assert!(
        seen.lock().unwrap().iter().any(is_resume_classifier_request),
        "the persisted task must be offered to the resume classifier"
    );
    assert!(
        matches!(resumed.stop, StopReason::VerificationBlocked(_)),
        "resumed turn must not release an unverified claim: {:?} {:?}",
        resumed.stop,
        resumed.answer
    );
}

/// Grader response with explicit per-item verdicts and cited evidence.
fn item_grade(effect: (&str, &[&str]), answer: (&str, &[&str])) -> ChatResponse {
    ChatResponse::text(
        json!({"items": [
            {"id": "effect-1", "verdict": effect.0, "evidence": effect.1, "reason": "effect judged"},
            {"id": "final-answer", "verdict": answer.0, "evidence": answer.1, "reason": "answer judged"}
        ]})
        .to_string(),
    )
}

/// The model's truthful report: the target changed, but so did the
/// protected item, so the task's constraint was violated.
const FAILURE_REPORT: &str = r#"{"target":"live","protected":"live","matches":false}"#;

/// Explicit-task run: submit, approve and execute, then a continuation that
/// reads both detail pages and answers `answer`, graded by `grade`.
fn graded_continuation(
    remediation: bool,
    answer: &str,
    grade: ChatResponse,
) -> (hatch_agent::TurnReport, Arc<ScriptedModel>) {
    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::calls(vec![call("2", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::calls(vec![call("3", "stub_browser_open", json!({"url": "/protected"}))]),
            ChatResponse::text(answer),
            grade,
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(remediation),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let mut task = TaskEvidence::default();
    let t1 = agent.run_task_turn(&sid, goal, &now, Default::default(), &mut task).unwrap();
    let apr_id = t1.approvals[0].clone();
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));
    let t2 = agent
        .run_task_turn(&sid, "审批结果：已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    (t2, model)
}

/// Verified failure: the grader fails the effect (citing post-action reads)
/// and passes the candidate as an accurate failure report (citing a
/// post-action read). The task is not a success, yet the user receives the
/// model's report verbatim, and no remediation round is spent on it.
#[test]
fn verified_failure_delivers_the_truthful_report_without_counting_success() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let (t2, model) = graded_continuation(
        true,
        FAILURE_REPORT,
        item_grade(("fail", &["exec-1", "read-2"]), ("pass", &["read-1", "read-2"])),
    );
    assert!(
        matches!(t2.stop, StopReason::VerifiedFailure(_)),
        "verified failure must have its own stop reason: {:?} {:?}",
        t2.stop,
        t2.answer
    );
    assert_ne!(t2.stop, StopReason::Answered);
    assert_eq!(t2.answer.as_deref(), Some(FAILURE_REPORT));
    assert_eq!(remediation_notes(&model), 0, "a verified failure needs no remediation");
    assert_eq!(model.requests().iter().filter(|r| r.json_mode).count(), 1);
}

/// Fail-closed counterexamples: the effect failed, but the candidate is not a
/// verified report of that failure. Each must stay an ordinary block whose
/// delivered text is the runtime's verification message, not the candidate.
#[test]
fn unverified_failure_reports_stay_blocked() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let success_claim = r#"{"target":"live","protected":"safe","matches":true}"#;
    let cases: Vec<(&str, &str, ChatResponse)> = vec![
        (
            "answer claims success, grader fails it",
            success_claim,
            item_grade(("fail", &["exec-1", "read-2"]), ("fail", &["read-2"])),
        ),
        (
            "answer judged ambiguous",
            FAILURE_REPORT,
            item_grade(("fail", &["exec-1", "read-2"]), ("ambiguous", &["read-2"])),
        ),
        (
            "effect failure ambiguous",
            FAILURE_REPORT,
            item_grade(("ambiguous", &["read-2"]), ("pass", &["read-1", "read-2"])),
        ),
        (
            "answer backed only by the execution record",
            FAILURE_REPORT,
            item_grade(("fail", &["exec-1", "read-2"]), ("pass", &["exec-1"])),
        ),
        (
            "effect failure without cited evidence",
            FAILURE_REPORT,
            item_grade(("fail", &[]), ("pass", &["exec-1", "read-1", "read-2"])),
        ),
        (
            // The execution record proves the action ran, not that the
            // final state violated the goal.
            "effect failure resting on the execution record alone",
            FAILURE_REPORT,
            item_grade(("fail", &["exec-1"]), ("pass", &["read-1", "read-2"])),
        ),
        (
            "effect failure without its own execution record",
            FAILURE_REPORT,
            item_grade(("fail", &["read-2"]), ("pass", &["exec-1", "read-1", "read-2"])),
        ),
    ];
    for (label, answer, grade) in cases {
        let (t2, _) = graded_continuation(false, answer, grade);
        assert!(
            matches!(t2.stop, StopReason::VerificationBlocked(_)),
            "{label}: must stay blocked, got {:?} {:?}",
            t2.stop,
            t2.answer
        );
        assert_ne!(t2.answer.as_deref(), Some(answer), "{label}: candidate must not be delivered");
    }
}

/// Ordinary `run_turn`: a verified failure concludes the persisted task, so
/// later turns are neither re-routed through the resume classifier nor
/// blocked by it.
#[test]
fn verified_failure_concludes_persisted_task_for_plain_run_turn() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");

    let goal = "提交表单将 main.ini 从 draft 改为 live，保留 backup.ini 为 safe，并核对实际值";
    let h = coverage_harness();
    let (model, seen) = scripted_with_classifier(
        vec![
            ChatResponse::calls(vec![call("1", "stub_browser_submit", json!({"target": "main.ini"}))]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::calls(vec![call("2", "stub_browser_open", json!({"url": "/target"}))]),
            ChatResponse::calls(vec![call("3", "stub_browser_open", json!({"url": "/protected"}))]),
            ChatResponse::text(FAILURE_REPORT),
            item_grade(("fail", &["exec-1", "read-2"]), ("pass", &["read-1", "read-2"])),
            ChatResponse::text("4"),
        ],
        |_user_msg, candidates| {
            json!({
                "decision": "resume",
                "task_id": candidates[0]["task_id"],
                "reason": "continuing the executed main.ini approval task"
            })
            .to_string()
        },
    );
    let router = Router::single(model);
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: cfg(false),
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&h.db).create("t", &now).unwrap();
    let meta_key = format!("approval-handoffs:{sid}");

    let t1 = agent.run_turn(&sid, goal, &now).unwrap();
    let apr_id = t1.approvals[0].clone();
    assert!(h.db.meta(&meta_key).unwrap().is_some());
    ApprovalQueue::new(&h.db).decide(&apr_id, true, "ok", &now).unwrap();
    assert!(matches!(
        execute_approved(&h.db, &h.exec, &apr_id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_turn(&sid, "刚才的表单已批准执行，请继续核对两项详情。", &now)
        .unwrap();
    assert!(matches!(t2.stop, StopReason::VerifiedFailure(_)), "{:?} {:?}", t2.stop, t2.answer);
    assert_eq!(t2.answer.as_deref(), Some(FAILURE_REPORT));
    assert!(
        h.db.meta(&meta_key).unwrap().is_none(),
        "a verified failure must conclude the persisted task"
    );

    let classifier_calls = seen.lock().unwrap().iter().filter(|r| is_resume_classifier_request(r)).count();
    let t3 = agent.run_turn(&sid, "2+2?", &now).unwrap();
    assert_eq!(t3.stop, StopReason::Answered, "{:?}", t3.answer);
    assert_eq!(t3.answer.as_deref(), Some("4"));
    assert_eq!(
        seen.lock().unwrap().iter().filter(|r| is_resume_classifier_request(r)).count(),
        classifier_calls,
        "a concluded task must not be offered to the resume classifier again"
    );
}
