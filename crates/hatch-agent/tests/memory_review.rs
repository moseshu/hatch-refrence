//! What the user said is weighed for memory before a turn ends, by the model
//! and not by its wording. These tests vary what happened in the turn, never
//! the phrasing of the request.

use hatch_agent::{Agent, AgentConfig, SessionStore, StopReason, TurnReport};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Role, Router, ToolCall};
use hatch_memory::MemoryStore;
use hatch_office::office_registry;
use hatch_policy::{ActionClass, Autonomy, Gatekeeper, PolicyConfig};
use hatch_store::Db;
use hatch_tools::ExecutorRegistry;
use serde_json::json;
use std::sync::Arc;

fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments: args }
}

fn save(id: &str, text: &str) -> ChatResponse {
    ChatResponse::calls(vec![call(
        id,
        "memory_add",
        json!({"subject": "user", "text": text}),
    )])
}

struct Turn {
    db: Db,
    model: Arc<ScriptedModel>,
    report: TurnReport,
    session: String,
}

impl Turn {
    fn run(input: &str, replies: Vec<ChatResponse>, config: AgentConfig, policy: PolicyConfig) -> Turn {
        let db = Db::open_in_memory().unwrap();
        let model = Arc::new(ScriptedModel::ok("m", replies));
        let router = Router::single(model.clone());
        let tools = office_registry();
        let executors = ExecutorRegistry::new();
        let gate = Gatekeeper::new(policy);
        let now = hatch_core::time::now();
        let session = SessionStore::new(&db).create("t", &now).unwrap();
        let report = Agent {
            db: &db,
            router: &router,
            tools: &tools,
            executors: &executors,
            gate: &gate,
            config,
        }
        .run_turn(&session, input, &now)
        .unwrap();
        Turn { db, model, report, session }
    }

    fn chat(input: &str, replies: Vec<ChatResponse>) -> Turn {
        Turn::run(input, replies, AgentConfig::default(), PolicyConfig::default())
    }

    fn saved(&self) -> Vec<String> {
        MemoryStore::new(&self.db)
            .current(&hatch_core::time::now())
            .unwrap()
            .into_iter()
            .map(|c| c.text)
            .collect()
    }

    /// Requests whose last message asks about memory.
    fn asked(&self) -> usize {
        self.model
            .requests()
            .iter()
            .filter(|r| {
                r.messages.last().is_some_and(|m| {
                    m.role == Role::User && m.text_content().contains("Nothing was saved to memory this turn")
                })
            })
            .count()
    }
}

#[test]
fn a_forgotten_statement_is_saved_before_the_answer() {
    // None of these share a phrase that could serve as a trigger.
    for (input, fact) in [
        ("我习惯按日期排序报告。这次简短确认。", "用户的报告按日期排序。"),
        ("猫粮快没了要买三文鱼味的，它只吃这个。回个好字。", "用户的猫只吃三文鱼味猫粮。"),
        ("Landscape diagrams read better for me. Just say OK.", "User finds landscape diagrams easier to read."),
    ] {
        let turn = Turn::chat(input, vec![
            ChatResponse::text("OK"),
            save("1", fact),
            ChatResponse::text("好"),
            ChatResponse::text("好"),
        ]);
        assert_eq!(turn.report.stop, StopReason::Answered);
        assert_eq!(turn.report.answer.as_deref(), Some("好"));
        assert_eq!(turn.saved(), [fact], "{input}");
        assert_eq!(turn.asked(), 1, "{input}");
        // The question and the withdrawn draft stay out of the transcript.
        let history = SessionStore::new(&turn.db).active(&turn.session).unwrap().1;
        assert!(history.iter().all(|m| !m.message.text_content().contains("Nothing was saved")));
        assert_eq!(history.iter().filter(|m| m.message.text_content() == "OK").count(), 0);
    }
}

#[test]
fn the_question_can_lead_to_a_save_and_nothing_else() {
    let turn = Turn::chat("聊聊周末。", vec![
        ChatResponse::text("好啊。"),
        ChatResponse::calls(vec![
            call("1", "propose_email", json!({"to": ["a@example.com"], "subject": "x", "body": "y"})),
            call("2", "memory_search", json!({"query": "周末"})),
        ]),
        ChatResponse::calls(vec![call("3", "memory_search", json!({"query": "周末"}))]),
    ]);
    assert_eq!(turn.report.answer.as_deref(), Some("好啊。"));
    assert!(turn.report.tool_calls.is_empty() && turn.report.approvals.is_empty());
    assert_eq!(turn.model.requests().len(), 3, "asked again once, not more");
}

#[test]
fn an_unanswered_question_does_not_cost_the_answer() {
    // The script ends after the draft: the question itself fails.
    let turn = Turn::chat("你好", vec![ChatResponse::text("你好")]);
    assert_eq!(turn.report.stop, StopReason::Answered);
    assert_eq!(turn.report.answer.as_deref(), Some("你好"));
}

#[test]
fn a_lookup_in_memory_alone_still_leaves_the_question_open() {
    let search = ChatResponse::calls(vec![call("1", "memory_search", json!({"query": "图表"}))]);
    let turn = Turn::chat("图表请都用横版。", vec![
        search,
        ChatResponse::text("好的。"),
        save("2", "用户的图表都用横版。"),
        ChatResponse::text("好的。"),
        ChatResponse::text("好的。"),
    ]);
    assert_eq!(turn.saved(), ["用户的图表都用横版。"]);
}

#[test]
fn a_saved_or_refused_memory_is_not_asked_about_again() {
    let turn = Turn::chat("图表请都用横版。", vec![
        save("1", "用户的图表都用横版。"),
        ChatResponse::text("好的。"),
        ChatResponse::text("好的。"),
    ]);
    assert_eq!(turn.asked(), 0);

    let mut read_only = PolicyConfig::default();
    read_only.set(ActionClass::WriteMemory, Autonomy::Suggest);
    let turn = Turn::run(
        "图表请都用横版。",
        vec![
            save("1", "用户的图表都用横版。"),
            ChatResponse::text("已记住。"),
            ChatResponse::text("当前无法保存。"),
        ],
        AgentConfig::default(),
        read_only,
    );
    assert!(turn.saved().is_empty());
    assert_eq!(turn.asked(), 0);
    // The refusal itself is on the list the model reviews.
    let texts: Vec<_> = turn.model.requests().iter().flat_map(|r| r.messages.clone()).map(|m| m.text_content()).collect();
    assert!(texts.iter().any(|t| t.contains("Recorded actions:") && t.contains("- memory_add(")), "{texts:?}");
    assert_eq!(turn.report.answer.as_deref(), Some("当前无法保存。"));
}

#[test]
fn a_review_of_other_work_carries_the_question_with_it() {
    let mail = json!({"to": ["a@example.com"], "subject": "x", "body": "y"});
    let turn = Turn::chat("把这封信发给 a@example.com。另外图表都用横版。", vec![
        ChatResponse::calls(vec![call("1", "propose_email", mail)]),
        ChatResponse::text("已提交审批。"),
        save("2", "用户的图表都用横版。"),
        ChatResponse::text("已提交审批，也记下了横版。"),
    ]);
    assert_eq!(turn.asked(), 1);
    assert_eq!(turn.saved(), ["用户的图表都用横版。"]);
    assert_eq!(turn.model.requests().len(), 4, "one review, not two");
}

#[test]
fn turns_without_new_words_of_the_user_are_not_asked() {
    for origin in ["wake:s", "job:daily", "subagent:r1", "chat:someone-else"] {
        let config = AgentConfig { origin: Some(origin.into()), ..Default::default() };
        let turn = Turn::run("继续", vec![ChatResponse::text("好")], config, PolicyConfig::default());
        assert_eq!(turn.model.requests().len(), 1, "{origin}");
    }
    let off = AgentConfig { completeness_check: false, ..Default::default() };
    let turn = Turn::run("继续", vec![ChatResponse::text("好")], off, PolicyConfig::default());
    assert_eq!(turn.model.requests().len(), 1);
}

#[test]
fn the_wording_of_a_memory_never_blocks_saving_it() {
    // Which part of a request lasts is the model's judgement: a phrase that
    // looks like a reply instruction can be the lasting fact itself.
    for (request, fact) in [
        ("请记住，回复客户邮件时要附上工单号。现在回答好的。", "回复客户邮件时要附上工单号。"),
        ("I prefer amber labels. Reply with OK.", "When replying about labels, the user means amber ones."),
    ] {
        let turn = Turn::chat(request, vec![save("1", fact), ChatResponse::text("OK"), ChatResponse::text("OK")]);
        assert_eq!(turn.saved(), [fact], "{request}");
    }
}

#[test]
fn a_lookup_instead_of_an_answer_is_asked_about_once_more() {
    let turn = Turn::chat("记住上次停机是电源故障。", vec![
        ChatResponse::text("我已经记下了：电源故障。"),
        ChatResponse::calls(vec![call("bad", "memory_search", json!({"query":"停机"}))]),
        save("ok", "上次停机是电源故障。"),
        ChatResponse::text("已记下了。"),
        ChatResponse::text("已记下了。"),
    ]);
    // The question is about judgement: the tools on offer stay what they were,
    // so that offering a single one does not suggest using it.
    let requests = turn.model.requests();
    let offered = |i: usize| requests[i].tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert!(offered(0).len() > 1);
    assert_eq!(offered(1), offered(0));
    assert_eq!(offered(2), offered(0));
    assert_eq!(turn.saved(), ["上次停机是电源故障。"]);
    assert_eq!(turn.report.answer.as_deref(), Some("已记下了。"));
}

#[test]
fn the_program_never_edits_an_answer_for_how_it_reads() {
    // Words about remembering are often the content that was asked for.
    for (input, answer) in [
        ("Draft a note to Alex.", "Hi Alex,\nI will remember to bring the tickets."),
        ("我的默认包装是什么？", "我已经记住了：你的默认包装是可回收纸盒。"),
        ("Is crate 7 in the warehouse? JSON only.", r#"{"crate":7,"stored":true}"#),
    ] {
        let turn = Turn::chat(input, vec![ChatResponse::text(answer), ChatResponse::text("nothing to save")]);
        assert_eq!(turn.report.answer.as_deref(), Some(answer));
    }
    // A save that only worked the second time is still a save.
    let wrong = json!({"subject": "user", "text": "用户爱喝绿茶。", "replaces": "clm_missing"});
    let turn = Turn::chat("请记住我爱喝绿茶。", vec![
        ChatResponse::calls(vec![call("1", "memory_add", wrong)]),
        save("2", "用户爱喝绿茶。"),
        ChatResponse::text("已记住：你爱喝绿茶。"),
        ChatResponse::text("已记住：你爱喝绿茶。"),
    ]);
    assert_eq!(turn.saved(), ["用户爱喝绿茶。"]);
    assert_eq!(turn.report.answer.as_deref(), Some("已记住：你爱喝绿茶。"));
}
