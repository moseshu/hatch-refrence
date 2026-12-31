//! The turn-end completeness self-check gives the model one chance
//! to compare the user's request with the actions actually taken.
//! Multi-step lookups qualify even when the model never acted.

use hatch_agent::{Agent, AgentConfig, SessionStore, StopReason};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Role, Router, ToolCall};
use hatch_memory::MemoryStore;
use hatch_policy::{ApprovalQueue, ApprovalStatus, Gatekeeper, PolicyConfig};
use hatch_store::Db;
use hatch_office::office_registry;
use hatch_tools::ExecutorRegistry;
use serde_json::json;
use std::sync::Arc;

fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments: args }
}

fn add(id: &str, text: &str) -> ChatResponse {
    ChatResponse::calls(vec![call(
        id,
        "memory_add",
        json!({"subject": "user", "text": text}),
    )])
}

fn search(id: &str, query: &str) -> ChatResponse {
    ChatResponse::calls(vec![call(id, "memory_search", json!({"query": query}))])
}

struct Rig {
    db: Db,
    exec: ExecutorRegistry,
    gate: Gatekeeper,
    tools: hatch_tools::Registry,
}

fn rig() -> Rig {
    Rig {
        db: Db::open_in_memory().unwrap(),
        exec: ExecutorRegistry::new(),
        gate: Gatekeeper::new(PolicyConfig::default()),
        tools: office_registry(),
    }
}

fn run(rig: &Rig, model: Arc<ScriptedModel>, cfg: AgentConfig, input: &str) -> hatch_agent::TurnReport {
    let router = Router::single(model);
    let agent = Agent {
        db: &rig.db,
        router: &router,
        tools: &rig.tools,
        executors: &rig.exec,
        gate: &rig.gate,
        config: cfg,
    };
    let now = hatch_core::time::now();
    let s = SessionStore::new(&rig.db).create("t", &now).unwrap();
    agent.run_turn(&s, input, &now).unwrap()
}

/// All user-role message texts across every request the model saw.
fn user_texts(model: &ScriptedModel) -> Vec<String> {
    model
        .requests()
        .iter()
        .flat_map(|r| r.messages.iter())
        .filter(|m| m.role == Role::User)
        .map(|m| m.text_content())
        .collect()
}

/// Check notes present in the final request's history. The note is
/// appended to the transcript once and then rides along in every
/// later request, so count it in the last request only.
fn check_notes(model: &ScriptedModel) -> usize {
    let reqs = model.requests();
    let Some(last) = reqs.last() else { return 0 };
    last.messages
        .iter()
        .filter(|m| m.role == Role::User && m.text_content().contains("System self-check"))
        .count()
}

#[test]
fn gate_intercepts_first_finish_and_model_remediates() {
    let rig = rig();
    // Model remembers only A, tries to finish; after the check it
    // remembers B too, then answers.
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            add("1", "事实A"),
            ChatResponse::text("记好了"),
            add("2", "事实B"),
            ChatResponse::text("都记好了"),
        ],
    ));
    let r = run(
        &rig,
        model.clone(),
        AgentConfig::default(),
        "记住事实A和事实B",
    );
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.answer.as_deref(), Some("都记好了"));
    assert_eq!(check_notes(&model), 1, "check injected exactly once");
    // The check message must carry the request and the executed action.
    let note = user_texts(&model)
        .into_iter()
        .find(|t| t.contains("System self-check"))
        .unwrap();
    assert!(note.contains("记住事实A和事实B"), "{note}");
    assert!(note.contains("memory_add"), "{note}");
    // Both facts landed in the bank.
    let store = MemoryStore::new(&rig.db);
    let now = hatch_core::time::now();
    assert!(!store.search("事实A", 5, &now).unwrap().is_empty());
    assert!(!store.search("事实B", 5, &now).unwrap().is_empty());
}

#[test]
fn gate_fires_at_most_once_per_turn() {
    let rig = rig();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            add("1", "事实A"),
            ChatResponse::text("记好了"),
            ChatResponse::text("确认无遗漏"),
        ],
    ));
    let r = run(&rig, model.clone(), AgentConfig::default(), "记住事实A");
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.answer.as_deref(), Some("确认无遗漏"));
    assert_eq!(check_notes(&model), 1);
    assert_eq!(model.requests().len(), 3);
}

#[test]
fn single_lookup_is_not_intercepted() {
    let rig = rig();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "mail_search", json!({"query": "x"}))]),
            ChatResponse::text("查完了"),
        ],
    ));
    let r = run(&rig, model.clone(), AgentConfig::default(), "查一下x");
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.answer.as_deref(), Some("查完了"));
    assert_eq!(check_notes(&model), 0);
    assert_eq!(model.requests().len(), 2);
}

#[test]
fn gate_recovers_a_missing_draft_after_multiple_lookups() {
    let rig = rig();
    let body = "Hello, this is the draft of the release announcement.";
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            search("1", "announcement format"),
            search("2", "release notes"),
            ChatResponse::text("I checked the announcement format and release notes."),
            ChatResponse::calls(vec![call(
                "3",
                "propose_email",
                json!({"to": ["editor@example.com"], "subject": "Release announcement", "body": body}),
            )]),
            ChatResponse::text("I submitted the draft for approval."),
        ],
    ));
    let report = run(
        &rig,
        model.clone(),
        AgentConfig::default(),
        "Draft a release announcement email for editor@example.com.",
    );

    assert_eq!(report.stop, StopReason::Answered);
    assert_eq!(report.tool_calls, ["memory_search", "memory_search", "propose_email"]);
    assert_eq!(check_notes(&model), 1);
    assert!(user_texts(&model).iter().any(|text| text.contains("No action recorded")));
    assert_eq!(report.approvals.len(), 1);
    let approval = ApprovalQueue::new(&rig.db).get(&report.approvals[0]).unwrap();
    assert_eq!(approval.status, ApprovalStatus::Pending);
    assert_eq!(approval.payload["body"].as_str(), Some(body));
}

#[test]
fn gate_can_finish_a_multi_step_lookup_with_an_answer_only() {
    let rig = rig();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            search("1", "release policies"),
            search("2", "repository conventions"),
            ChatResponse::text("I found no saved information about either."),
            ChatResponse::text("I found no saved information about either."),
        ],
    ));
    let report = run(
        &rig,
        model.clone(),
        AgentConfig::default(),
        "What release policies and repository conventions have I saved?",
    );

    assert_eq!(report.stop, StopReason::Answered);
    assert_eq!(report.tool_calls, ["memory_search", "memory_search"]);
    assert!(report.approvals.is_empty());
    assert_eq!(check_notes(&model), 1);
}

#[test]
fn a_conversational_answer_is_delivered_as_written() {
    // Asked aside whether there was anything to remember; whatever the
    // model says to that is not the answer and leaves no trace.
    let rig = rig();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![ChatResponse::text("你好"), ChatResponse::text("nothing to save")],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &rig.db,
        router: &router,
        tools: &rig.tools,
        executors: &rig.exec,
        gate: &rig.gate,
        config: AgentConfig::default(),
    };
    let now = hatch_core::time::now();
    let sessions = SessionStore::new(&rig.db);
    let sid = sessions.create("t", &now).unwrap();
    let r = agent.run_turn(&sid, "你好", &now).unwrap();
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.answer.as_deref(), Some("你好"));
    assert_eq!(r.model_calls, 2);
    let history: Vec<_> = sessions.active(&sid).unwrap().1.iter().map(|m| m.message.text_content()).collect();
    assert_eq!(history, ["你好", "你好"]);
}

#[test]
fn gate_skips_when_step_budget_too_tight() {
    let rig = rig();
    // max_steps=3: after the write (step 0) and the finish attempt
    // (step 1) only the forced text-only last step remains — no room
    // to remediate, so the check must not fire.
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![add("1", "事实A"), ChatResponse::text("记好了")],
    ));
    let cfg = AgentConfig { max_steps: 3, ..Default::default() };
    let r = run(&rig, model.clone(), cfg, "记住事实A");
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.answer.as_deref(), Some("记好了"));
    assert_eq!(check_notes(&model), 0);
    assert_eq!(model.requests().len(), 2);
}

#[test]
fn gate_can_be_disabled_by_config() {
    let rig = rig();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![add("1", "事实A"), ChatResponse::text("记好了")],
    ));
    let cfg = AgentConfig { completeness_check: false, ..Default::default() };
    let r = run(&rig, model.clone(), cfg, "记住事实A");
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(check_notes(&model), 0);
    assert_eq!(model.requests().len(), 2);
}

struct StubEmailExecutor;

impl hatch_tools::ActionExecutor for StubEmailExecutor {
    fn write_target(&self, payload: &serde_json::Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["mail", "me"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "send_email"
    }
    fn execute(
        &self,
        _payload: &serde_json::Value,
        _ctx: &hatch_tools::ExecContext,
    ) -> hatch_core::Result<String> {
        Ok("sent".into())
    }
    fn verify(
        &self,
        _payload: &serde_json::Value,
        _output: &str,
        _ctx: &hatch_tools::ExecContext,
    ) -> hatch_core::Result<hatch_tools::verification::EvidenceCheck> {
        Ok(hatch_tools::verification::EvidenceCheck {
            verdict: hatch_tools::verification::Verdict::Pass,
            ..hatch_tools::verification::EvidenceCheck::unknown("stub-mail-verify", "verified")
        })
    }
}

fn rig_with_email_exec() -> Rig {
    let mut r = rig();
    r.exec = ExecutorRegistry::new().with(Arc::new(StubEmailExecutor));
    r
}

#[test]
fn pending_approval_answer_reports_concrete_action_and_excludes_preview_from_trusted_history() {
    let rig = rig();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call(
                "1",
                "propose_email",
                json!({
                    "to": ["editor@example.com"],
                    "subject": "正式报名确认",
                    "body": "PRIVATE_BODY_MARKER_DO_NOT_LEAK"
                }),
            )]),
            ChatResponse::text("已经发完了。"),
        ],
    ));
    let router = Router::single(model);
    let agent = Agent {
        db: &rig.db,
        router: &router,
        tools: &rig.tools,
        executors: &rig.exec,
        gate: &rig.gate,
        config: AgentConfig {
            completeness_check: false,
            ..Default::default()
        },
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&rig.db).create("t", &now).unwrap();
    let report = agent
        .run_turn(&sid, "给 editor@example.com 发一封正式报名确认邮件", &now)
        .unwrap();
    assert_eq!(report.stop, StopReason::Answered);
    assert_eq!(report.approvals.len(), 1);
    let approval_id = &report.approvals[0];
    let answer = report.answer.as_deref().unwrap_or("");
    assert!(!answer.contains("已经发完了"), "untrusted candidate leaked: {answer}");
    assert!(answer.contains(approval_id), "{answer}");
    assert!(answer.contains("正式报名确认"), "{answer}");
    assert!(answer.contains("send_email"), "{answer}");
    assert!(answer.contains("待审批，尚未执行"), "{answer}");
    assert!(answer.contains("批准前不会自动执行"), "{answer}");
    assert!(
        !answer.contains("PRIVATE_BODY_MARKER_DO_NOT_LEAK"),
        "preview body leaked into pending approval reply: {answer}"
    );
    // Trusted assistant messages persisted in session history must not contain raw preview body.
    let (_, history) = SessionStore::new(&rig.db).active(&sid).unwrap();
    let assistant_msgs: Vec<_> = history
        .iter()
        .filter(|row| row.message.role == Role::Assistant && row.message.tool_calls.is_empty())
        .map(|row| row.message.text_content())
        .collect();
    assert!(!assistant_msgs.is_empty());
    for msg in &assistant_msgs {
        assert!(
            !msg.contains("PRIVATE_BODY_MARKER_DO_NOT_LEAK"),
            "preview body leaked into trusted session history: {msg}"
        );
    }
}

#[test]
fn approval_approved_and_executed_resumes_original_goal_without_remediation() {
    let rig = rig_with_email_exec();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            // Turn 1: queue approval, pass Turn 1 self-check, finish pending approval.
            ChatResponse::calls(vec![call(
                "1",
                "propose_email",
                json!({
                    "to": ["ops@example.com"],
                    "subject": "变更配置",
                    "body": "PRIVATE_EXEC_BODY_MARKER"
                }),
            )]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::text("已提交审批，等待批准。"),
            // Turn 2 (after approval approved & executed): model attempts early finish,
            // self-check fires with the ORIGINAL goal and executed approval record.
            ChatResponse::text("已完成。"),
            ChatResponse::text("已按要求核对两项详情并完成。"),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &rig.db,
        router: &router,
        tools: &rig.tools,
        executors: &rig.exec,
        gate: &rig.gate,
        config: AgentConfig {
            completeness_check: true,
            verification_remediation: false,
            ..Default::default()
        },
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&rig.db).create("t", &now).unwrap();
    let mut task = hatch_agent::TaskEvidence::default();
    let original_goal = "修改配置并执行后分别打开两项详情核对实际值";

    let first = agent
        .run_task_turn(&sid, original_goal, &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(first.approvals.len(), 1);
    let approval_id = first.approvals[0].clone();
    ApprovalQueue::new(&rig.db)
        .decide(&approval_id, true, "approved in test", &now)
        .unwrap();
    assert!(matches!(
        hatch_tools::execute_approved(&rig.db, &rig.exec, &approval_id, &now).unwrap(),
        hatch_tools::ExecOutcome::Executed(_)
    ));

    let resume_input = "审批结果：已批准并执行。需要执行结果时可以用 approval_status 查询。请继续。";
    let second = agent
        .run_task_turn(&sid, resume_input, &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(second.stop, StopReason::Answered);
    assert_eq!(second.answer.as_deref(), Some("已按要求核对两项详情并完成。"));

    let self_checks: Vec<String> = user_texts(&model)
        .into_iter()
        .filter(|t| t.contains("System self-check"))
        .collect();
    assert!(self_checks.len() >= 2, "expected Turn 1 and Turn 2 self-checks");
    for msg in &self_checks {
        assert!(
            !msg.contains("PRIVATE_EXEC_BODY_MARKER"),
            "raw approval arguments leaked into self-check: {msg}"
        );
    }
    let first_note = &self_checks[0];
    assert!(first_note.contains(&approval_id), "{first_note}");
    assert!(first_note.contains("待审批，尚未执行"), "{first_note}");
    let note = self_checks.last().unwrap();
    assert!(note.contains(original_goal), "self-check lost original goal: {note}");
    assert!(!note.contains("User request: \"审批结果"), "{note}");
    assert!(note.contains(&approval_id), "{note}");
    assert!(note.contains("已批准并执行"), "{note}");
    assert!(!note.contains("No action recorded"), "{note}");
}

#[test]
fn approval_rejected_marks_unexecuted_and_preserves_original_goal() {
    let rig = rig();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call(
                "1",
                "propose_email",
                json!({
                    "to": ["ops@example.com"],
                    "subject": "变更配置",
                    "body": "修改 main.ini"
                }),
            )]),
            ChatResponse::text("已提交审批。"),
            ChatResponse::text("已提交审批，等待批准。"),
            ChatResponse::text("已收到拒绝。"),
            ChatResponse::text("审批被拒绝，配置未修改。"),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &rig.db,
        router: &router,
        tools: &rig.tools,
        executors: &rig.exec,
        gate: &rig.gate,
        config: AgentConfig {
            completeness_check: true,
            verification_remediation: false,
            ..Default::default()
        },
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&rig.db).create("t", &now).unwrap();
    let mut task = hatch_agent::TaskEvidence::default();
    let original_goal = "修改配置并核对两项详情";

    let first = agent
        .run_task_turn(&sid, original_goal, &now, Default::default(), &mut task)
        .unwrap();
    let approval_id = first.approvals[0].clone();
    ApprovalQueue::new(&rig.db)
        .decide(&approval_id, false, "rejected in test", &now)
        .unwrap();

    let second = agent
        .run_task_turn(&sid, "审批结果：已拒绝。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(second.stop, StopReason::Answered);
    assert_eq!(second.answer.as_deref(), Some("审批被拒绝，配置未修改。"));

    let note = user_texts(&model)
        .into_iter()
        .rev()
        .find(|t| t.contains("System self-check"))
        .expect("completeness self-check should fire on resumed turn");
    assert!(note.contains(original_goal), "{note}");
    assert!(note.contains(&approval_id), "{note}");
    assert!(note.contains("未执行，状态 rejected"), "{note}");
    assert!(!note.contains("已批准并执行"), "{note}");
}

#[test]
fn multi_round_approvals_preserve_initial_goal_and_all_approval_records() {
    let rig = rig_with_email_exec();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            // Turn 1: queue approval #1
            ChatResponse::calls(vec![call(
                "1",
                "propose_email",
                json!({"to": ["a@example.com"], "subject": "第一步", "body": "body1"}),
            )]),
            ChatResponse::text("第一步已提交审批。"),
            ChatResponse::text("等待第一步审批。"),
            // Turn 2: queue approval #2
            ChatResponse::calls(vec![call(
                "2",
                "propose_email",
                json!({"to": ["b@example.com"], "subject": "第二步", "body": "body2"}),
            )]),
            ChatResponse::text("第二步已提交审批。"),
            ChatResponse::text("等待第二步审批。"),
            // Turn 3: final resume self-check must still carry Turn 1's initial goal + both approvals
            ChatResponse::text("两步都完成了。"),
            ChatResponse::text("两步均已核对完成。"),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &rig.db,
        router: &router,
        tools: &rig.tools,
        executors: &rig.exec,
        gate: &rig.gate,
        config: AgentConfig {
            completeness_check: true,
            verification_remediation: false,
            ..Default::default()
        },
    };
    let now = hatch_core::time::now();
    let sid = SessionStore::new(&rig.db).create("t", &now).unwrap();
    let mut task = hatch_agent::TaskEvidence::default();
    let initial_goal = "依次发送两封确认邮件并在全部执行后核对回执";

    let t1 = agent
        .run_task_turn(&sid, initial_goal, &now, Default::default(), &mut task)
        .unwrap();
    let apr1 = t1.approvals[0].clone();
    ApprovalQueue::new(&rig.db).decide(&apr1, true, "ok", &now).unwrap();
    assert!(matches!(
        hatch_tools::execute_approved(&rig.db, &rig.exec, &apr1, &now).unwrap(),
        hatch_tools::ExecOutcome::Executed(_)
    ));

    let t2 = agent
        .run_task_turn(&sid, "审批结果：第一步已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    let apr2 = t2.approvals[0].clone();
    ApprovalQueue::new(&rig.db).decide(&apr2, true, "ok", &now).unwrap();
    assert!(matches!(
        hatch_tools::execute_approved(&rig.db, &rig.exec, &apr2, &now).unwrap(),
        hatch_tools::ExecOutcome::Executed(_)
    ));

    let t3 = agent
        .run_task_turn(&sid, "审批结果：第二步已批准并执行。请继续。", &now, Default::default(), &mut task)
        .unwrap();
    assert_eq!(t3.stop, StopReason::Answered);
    assert_eq!(t3.answer.as_deref(), Some("两步均已核对完成。"));

    let note = user_texts(&model)
        .into_iter()
        .rev()
        .find(|t| t.contains("System self-check"))
        .expect("completeness self-check should fire on final resumed turn");
    assert!(note.contains(initial_goal), "{note}");
    assert!(note.contains(&apr1), "{note}");
    assert!(note.contains(&apr2), "{note}");
}

/// Two tools that write the same thing, and a service that never confirms.
struct Unconfirmed(&'static str);

impl hatch_tools::Tool for Unconfirmed {
    fn spec(&self) -> hatch_llm::ToolSpec {
        hatch_llm::ToolSpec {
            name: self.0.into(),
            description: "Set a board cell.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }
    fn class(&self) -> hatch_policy::ActionClass {
        hatch_policy::ActionClass::WriteFile
    }
    fn plan(
        &self,
        _args: &serde_json::Value,
        _ctx: &hatch_tools::ToolContext,
    ) -> hatch_core::Result<hatch_tools::PlannedAction> {
        Ok(hatch_tools::PlannedAction { summary: self.0.into(), ..Default::default() })
    }
    fn call(
        &self,
        _args: &serde_json::Value,
        _ctx: &hatch_tools::ToolContext,
    ) -> hatch_core::Result<hatch_tools::ToolOutput> {
        Err(hatch_core::Error::Invalid("runs via approval".into()))
    }
    fn to_approval(
        &self,
        args: &serde_json::Value,
        ctx: &hatch_tools::ToolContext,
    ) -> hatch_core::Result<Option<hatch_policy::NewApproval>> {
        Ok(Some(hatch_policy::NewApproval {
            idempotency_key: self.0.into(),
            kind: "board_set".into(),
            class: hatch_policy::ActionClass::WriteFile,
            title: self.0.into(),
            preview: self.0.into(),
            payload: json!({"corrects": args["corrects_approval"]}),
            reasons: vec![],
            origin: ctx.origin.clone(),
            turn_id: String::new(),
            ttl: chrono::Duration::hours(1),
        }))
    }
}

struct NoAnswer(Arc<std::sync::atomic::AtomicUsize>, fn() -> hatch_core::Error);

impl hatch_tools::ActionExecutor for NoAnswer {
    fn write_target(&self, payload: &serde_json::Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["board"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "board_set"
    }
    fn execute(
        &self,
        _payload: &serde_json::Value,
        _ctx: &hatch_tools::ExecContext,
    ) -> hatch_core::Result<String> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err((self.1)())
    }
}

/// The check must not call an unconfirmed write, or the refusal to do it
/// again, a failure to be made up for.
#[test]
fn an_unconfirmed_write_is_listed_as_unknown_and_its_refused_retry_as_not_run() {
    let mut rig = rig();
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    rig.tools = office_registry()
        .with(Arc::new(Unconfirmed("board_set")))
        .with(Arc::new(Unconfirmed("board_retry")));
    rig.exec = ExecutorRegistry::new().with(Arc::new(NoAnswer(runs.clone(), || {
        hatch_core::Error::UnknownOutcome("no confirmation".into())
    })));
    let first = ApprovalQueue::id_for_key("board_set");
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "board_set", json!({}))]),
            ChatResponse::calls(vec![call("2", "board_retry", json!({"corrects_approval": first}))]),
            ChatResponse::text("结果未知，请核对。"),
            ChatResponse::text("结果未知，请核对。"),
            ChatResponse::text("结果未知，请核对。"),
        ],
    ));
    run(&rig, model.clone(), AgentConfig::default(), "设置一个单元格");
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    let note = user_texts(&model)
        .into_iter()
        .find(|t| t.contains("System self-check"))
        .expect("the check ran");
    let line = |tool: &str| note.lines().find(|l| l.starts_with(&format!("- {tool}("))).unwrap().to_string();
    assert!(line("board_set").contains("outcome unknown"), "{note}");
    assert!(line("board_retry").contains("not run"), "{note}");
    assert!(!note.contains("execution failed"), "{note}");
}

#[test]
fn a_reported_error_does_not_rule_out_a_write_even_after_checking_the_ledger() {
    let mut rig = rig();
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    rig.tools = office_registry().with(Arc::new(Unconfirmed("board_set")));
    rig.exec = ExecutorRegistry::new().with(Arc::new(NoAnswer(runs.clone(), || {
        hatch_core::Error::Connector("reply interrupted".into())
    })));
    let id = ApprovalQueue::id_for_key("board_set");
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "board_set", json!({}))]),
            ChatResponse::calls(vec![call("2", "approval_status", json!({"id": id}))]),
            ChatResponse::text("未收到确认。"),
            ChatResponse::text("未收到确认，结果待核对。"),
            ChatResponse::calls(vec![call("3", "approval_status", json!({"id": id}))]),
            ChatResponse::text("只查到了上次的记录，仍需核对原操作。"),
        ],
    ));
    let router = Router::single(model.clone());
    let agent = Agent {
        db: &rig.db,
        router: &router,
        tools: &rig.tools,
        executors: &rig.exec,
        gate: &rig.gate,
        config: AgentConfig::default(),
    };
    let now = hatch_core::time::now();
    let session = SessionStore::new(&rig.db).create("t", &now).unwrap();
    agent.run_turn(&session, "设置一个单元格", &now).unwrap();
    let before = model.requests().len();
    agent.run_turn(&session, "现在能确定写入了吗？", &now).unwrap();
    let followup = model.requests();
    assert_eq!(followup.len(), before + 2);
    for req in &followup[before..] {
        let system = req
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.text_content())
            .collect::<Vec<_>>()
            .join("\n");
        for rule in [
            "not a live service check",
            "未取得回执",
            "first verify the original",
            "rule out duplicates",
        ] {
            assert!(system.contains(rule), "follow-up missing {rule}");
        }
    }
    assert!(followup.last().unwrap().messages.iter().any(|m| {
        m.tool_call_id.as_deref() == Some("3") && m.text_content().contains("未重新探测服务")
    }));
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    let history = followup
        .last()
        .unwrap()
        .messages
        .iter()
        .map(|m| m.text_content())
        .collect::<Vec<_>>()
        .join("\n");
    for expected in [
        "执行报错",
        "reply interrupted",
        "(status failed)",
        "审批记录无法确认是否已生效",
        "Without independent confirmation",
        "board_set({}) (execution error, external effect unknown",
    ] {
        assert!(history.contains(expected), "missing {expected}: {history}");
    }
}
