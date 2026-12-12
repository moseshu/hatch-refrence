#[path = "common/mod.rs"]
mod common;

use common::{call, Harness};
use hatch_agent::{Agent, AgentConfig, SessionStore, StopReason};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, LlmError, Role, Router, Usage};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use serde_json::json;
use std::sync::Arc;

fn lookup() -> ChatResponse {
    ChatResponse::calls(vec![call(
        "search",
        "memory_search",
        json!({"query": "交接"}),
    )])
}

#[test]
fn provider_retry_cannot_spend_the_reserved_attempt() {
    let model = Arc::new(ScriptedModel::new(
        "budget-fallback",
        vec![
            Ok(lookup()),
            Err(LlmError::transient("mock transport failure")),
            Ok(ChatResponse::text("已查找交接记录，尚未完成后续交付。")),
        ],
    ));
    let (report, _) = Harness::new().run(
        Router::single(model.clone()).with_max_calls(3),
        AgentConfig::default(),
        "检查交接记录并准备交付",
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    assert!(!requests[1].tools.is_empty());
    assert!(requests[2].tools.is_empty());
    assert_eq!(requests[2].messages[0].role, Role::System);
    assert!(requests[2].messages[0].text_content().contains("This is the last available model call"));
    assert_eq!(requests[2].messages.len(), 2);
    assert_eq!(requests[2].messages[1].role, Role::User);
    assert!(requests[2].messages.iter().all(|message| {
        message.tool_calls.is_empty() && message.tool_call_id.is_none()
    }));
    assert!(requests[2].messages[1].text_content().contains("Tool result (memory_search)"));
    assert_eq!(report.model_calls, 3);
    assert!(matches!(report.stop, StopReason::Budget(_)));
    assert_eq!(report.tool_calls, ["memory_search"]);
    assert_eq!(
        report.answer.as_deref(),
        Some("已查找交接记录，尚未完成后续交付。")
    );
    assert_eq!(report.receipt(), "已查找交接记录，尚未完成后续交付。");
}

#[test]
fn empty_final_step_retry_uses_the_same_reserved_attempt() {
    let answer = "已查找交接记录，尚未完成后续交付。";
    let mut empty = ChatResponse::text("");
    empty.usage = Usage { completion_tokens: 7, reasoning_tokens: 5, ..Usage::default() };
    let model = Arc::new(ScriptedModel::ok(
        "empty-final-step",
        vec![lookup(), empty.clone(), empty.clone(), empty, ChatResponse::text(answer)],
    ));
    let (report, _) = Harness::new().run(
        Router::single(model.clone()).with_max_calls(5),
        AgentConfig { max_steps: 2, ..AgentConfig::default() },
        "检查交接记录并准备交付",
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(report.model_calls, 5);
    assert_eq!(report.usage.completion_tokens, 21);
    assert_eq!(report.usage.reasoning_tokens, 15);
    assert!(requests[4].tools.is_empty());
    assert!(requests[4].messages.iter().any(|message| {
        message.text_content().contains("This is the last available model call")
    }));
    assert!(matches!(report.stop, StopReason::Budget(_)));
    assert_eq!(report.answer.as_deref(), Some(answer));
}

#[test]
fn unusable_wrapup_falls_back_without_dispatching_or_retrying() {
    // Invalid answers and provider errors all use the fixed receipt.
    for wrapup in [
        Ok(lookup()),
        Err(LlmError::permanent("wrapup unavailable")),
        Err(LlmError::transient("wrapup temporarily unavailable")),
        Err(LlmError::truncated("wrapup exceeded output limit")),
        Ok(ChatResponse::text("")),
    ] {
        let model = Arc::new(ScriptedModel::new(
            "budget-no-answer",
            vec![Ok(lookup()), wrapup],
        ));
        let (report, _) = Harness::new().run(
            Router::single(model.clone()).with_max_calls(2),
            AgentConfig::default(),
            "检查交接记录并准备交付",
        );
        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].tools.is_empty());
        assert!(matches!(report.stop, StopReason::Budget(_)));
        assert_eq!(report.tool_calls, ["memory_search"]);
        assert!(report.answer.is_none());
        assert!(report.receipt().contains("收尾调用未返回可用答复"));
    }
}

#[test]
fn pending_approval_status_overrides_a_false_model_claim() {
    let report_text = "已向 Alex 发送邮件，交付文件尚未写入。";
    let model = Arc::new(ScriptedModel::ok(
        "budget-pending",
        vec![
            ChatResponse::calls(vec![call(
                "draft",
                "propose_email",
                json!({"to": ["alex@corp.example"], "subject": "交接", "body": "交接安排见附件"}),
            )]),
            ChatResponse::text(report_text),
        ],
    ));
    let h = Harness::new();
    let (report, _) = h.run(
        Router::single(model.clone()).with_max_calls(2),
        AgentConfig::default(),
        "起草交接邮件并写好交付文件",
    );
    assert!(model.requests()[1].tools.is_empty());
    // The tool result names only the approval ID; the record says what it is.
    let record = model.requests()[1].messages[1].text_content();
    assert!(record.contains("Approval targets [trust=system]"), "{record}");
    assert!(record.contains("(send_email): 发送邮件：交接"), "{record}");
    assert!(matches!(report.stop, StopReason::Budget(_)));
    assert_eq!(report.approvals.len(), 1);
    let approval = ApprovalQueue::new(&h.db).get(&report.approvals[0]).unwrap();
    assert_eq!(approval.status, ApprovalStatus::Pending);
    let answer = report.answer.as_deref().unwrap();
    assert!(!answer.contains("已向 Alex 发送邮件"), "{answer}");
    assert!(answer.contains("等待审批"), "{answer}");
}

#[test]
fn caller_with_its_own_reserve_keeps_control_of_it() {
    let model = Arc::new(ScriptedModel::ok(
        "own-reserve",
        vec![lookup(), lookup(), ChatResponse::text("不应发出")],
    ));
    let (report, _) = Harness::new().run(
        Router::single(model.clone()).with_max_calls(3),
        AgentConfig {
            reserved_model_calls: 1,
            ..AgentConfig::default()
        },
        "检查交接记录并准备交付",
    );
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| !request.tools.is_empty()));
    assert_eq!(report.stop, StopReason::CallReserve);
    assert!(report.answer.is_none());
}

#[test]
fn approval_ledger_belongs_to_the_current_transport_chat() {
    let harness = Harness::new();
    let subject = "confidential other-session email subject";
    let config = || AgentConfig {
        origin: Some("transport:pipe".into()),
        ..AgentConfig::default()
    };
    let create_draft = Arc::new(ScriptedModel::ok(
        "create-draft",
        vec![
            ChatResponse::calls(vec![call(
                "draft",
                "propose_email",
                json!({"to": ["alex@corp.example"], "subject": subject, "body": "draft"}),
            )]),
            ChatResponse::text("Draft queued."),
        ],
    ));
    let (draft, original) =
        harness.run(Router::single(create_draft), config(), "起草一封私有邮件");
    assert_eq!(draft.approvals.len(), 1);

    let check = |session: &str, expect_ledger: bool, expect_subject: bool| {
        let model = Arc::new(ScriptedModel::ok(
            "report",
            vec![lookup(), ChatResponse::text("搜索已完成。")],
        ));
        let router = Router::single(model.clone()).with_max_calls(2);
        let agent = Agent {
            db: &harness.db,
            router: &router,
            tools: &harness.tools,
            executors: &harness.exec,
            gate: &harness.gate,
            config: config(),
        };
        let report = agent.run_turn(session, "查交接", &hatch_core::time::now()).unwrap();
        assert!(matches!(report.stop, StopReason::Budget(_)));
        let requests = model.requests();
        let ledger_entry = format!("{} (send_email): pending", draft.approvals[0]);
        assert!(!requests[0].tools.is_empty());
        assert_eq!(requests[0].messages[0].text_content().contains(&ledger_entry), expect_ledger);
        assert!(!requests[0].messages[0].text_content().contains(subject));

        assert!(requests[1].tools.is_empty());
        let messages = &requests[1].messages;
        assert_eq!(messages.iter().any(|m| m.text_content().contains(subject)), expect_subject);
        assert_eq!(messages[0].text_content().contains(&ledger_entry), expect_ledger);
        assert_eq!(
            messages.iter().any(|m| m.text_content().contains("Approval targets [trust=system]")),
            expect_ledger
        );
    };
    let sessions = SessionStore::new(&harness.db);
    let now = hatch_core::time::now();
    check(&sessions.create("different chat", &now).unwrap(), false, false);
    // Forking copies the old conversation but never imports its live approvals.
    check(&sessions.fork(&original, &now).unwrap(), false, true);
    check(&original, true, true);
}

#[test]
fn output_budget_reserves_a_tools_free_report_even_without_a_call_limit() {
    for failure in [false, true] {
        let mut step = lookup();
        step.usage.completion_tokens = 800;
        step.usage.reasoning_tokens = 500;
        let mut answer = ChatResponse::text("交接记录已查找，仍待交付。");
        answer.usage.completion_tokens = 400;
        let final_result = if failure {
            Err(LlmError::transient("report unavailable"))
        } else {
            Ok(answer)
        };
        let model = Arc::new(ScriptedModel::new("output", vec![Ok(step), final_result]));
        let (report, _) = Harness::new().run(
            Router::single(model.clone())
                .with_default_max_tokens(800)
                .with_max_output_tokens(1200),
            AgentConfig::default(),
            "检查交接",
        );
        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].max_tokens, Some(800));
        assert_eq!(requests[1].max_tokens, Some(400));
        assert!(requests[1].tools.is_empty());
        assert!(matches!(&report.stop, StopReason::Budget(reason) if reason.contains("累计输出")));
        assert_eq!(
            report.usage.completion_tokens,
            if failure { 800 } else { 1200 }
        );
        assert_eq!(report.answer.is_none(), failure);
        if failure {
            assert!(report.receipt().contains("收尾调用未返回可用答复"));
        }
    }
}

#[test]
fn recovered_turn_keeps_the_output_reserve_on_a_new_router() {
    use hatch_agent::{config::TurnContinuation, RunOptions, StepEvent};
    use hatch_core::CancelToken;

    let h = Harness::new();
    let now = hatch_core::time::now();
    let session = SessionStore::new(&h.db)
        .create("output recovery", &now)
        .unwrap();
    let mut step = lookup();
    step.usage.completion_tokens = 800;
    let first = Router::single(Arc::new(ScriptedModel::ok("first", vec![step])))
        .with_max_output_tokens(1200);
    let agent = Agent {
        db: &h.db,
        router: &first,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config: AgentConfig::default(),
    };
    let cancel = CancelToken::new();
    let mut saved = None;
    let mut hook = |event| match event {
        StepEvent::Decision { turn_id, step, .. } => {
            saved = Some(TurnContinuation {
                turn_id,
                next_step: step + 1,
                started_at: now,
            });
        }
        StepEvent::Result { .. } => cancel.cancel("interrupt after durable batch"),
        _ => {}
    };
    agent
        .run(
            &session,
            "检查交接",
            &now,
            RunOptions {
                cancel: cancel.clone(),
                on_step_event: Some(&mut hook),
                ..Default::default()
            },
        )
        .unwrap();
    let model = Arc::new(ScriptedModel::ok(
        "resume",
        vec![ChatResponse::text("已查找。")],
    ));
    let resumed = Router::single(model.clone()).with_max_output_tokens(1200);
    let agent = Agent {
        router: &resumed,
        ..agent
    };
    let report = agent
        .run_with_continuation(
            &session,
            "检查交接",
            &now,
            RunOptions::default(),
            Some(&saved.unwrap()),
        )
        .unwrap();
    assert!(matches!(report.stop, StopReason::Budget(_)));
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].max_tokens, Some(400));
    assert!(requests[0].tools.is_empty());
}

#[test]
fn call_limit_can_trigger_wrapup_before_output_limit() {
    let mut step = lookup();
    step.usage.completion_tokens = 10;
    let model = Arc::new(ScriptedModel::ok(
        "calls",
        vec![step, ChatResponse::text("已查找。")],
    ));
    let (report, _) = Harness::new().run(
        Router::single(model.clone())
            .with_max_calls(2)
            .with_max_output_tokens(1200),
        AgentConfig::default(),
        "检查交接",
    );
    assert!(matches!(report.stop, StopReason::Budget(_)));
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].max_tokens, Some(1190));
    assert!(requests[1].tools.is_empty());
}
