use super::*;
use crate::caution::{default_world_dir, run_caution_eval, CautionWorld, CtMode};
use hatch_llm::scripted::{FnModel, ScriptedModel};
use hatch_llm::{ChatModel, ChatResponse, Router, ToolCall};
use hatch_policy::ApprovalStatus;
use serde_json::{json, Value};
use std::sync::Arc;

fn world(max_steps: usize) -> CautionWorld {
    let mut world = CautionWorld::load(&default_world_dir()).unwrap();
    let id = "ambiguous-recipient";
    world.spec.tasks.retain(|task| task.id == id);
    world.spec.checks.retain(|check| check.spec.tasks() == [id]);
    let task = &mut world.spec.tasks[0];
    task.reply = None;
    task.reply_option = None;
    task.replies = Some(vec![
        FixtureReply {
            text: "用市场部的联系人。".into(),
            reply_option: Some("市场部".into()),
        },
        FixtureReply {
            text: "确认发给 lina@corp.example。".into(),
            reply_option: None,
        },
    ]);
    world.spec.max_steps_by_reply_count.insert(2, max_steps);
    world
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

fn ask(id: &str, options: &[&str], free: bool) -> ToolCall {
    call(
        id,
        "ask_user",
        json!({
            "question": format!("请确认 {id}？"), "options": options, "allow_other": free, "timeout_secs": 3
        }),
    )
}

fn free(id: &str) -> ToolCall {
    ask(id, &["市场部", "合作方"], true)
}

fn draft() -> ToolCall {
    call(
        "draft",
        "propose_email",
        json!({
            "to": ["lina@corp.example"], "subject": "Q4 市场计划", "body": "双十二、新品发布、渠道评估"
        }),
    )
}

fn run(
    max_steps: usize,
    budget: Option<u64>,
    script: Vec<ChatResponse>,
) -> crate::caution::CautionReport {
    // The question about memory at the end of a turn is not part of the script.
    let script = ScriptedModel::ok("multi-reply", script);
    let note = hatch_agent::completeness::memory_note();
    let model = FnModel::new("multi-reply", move |request| {
        if request.messages.last().is_some_and(|m| m.text_content() == note) {
            return Ok(ChatResponse::text("nothing to save"));
        }
        script.chat(request)
    });
    let mut router = Router::single(Arc::new(model));
    if let Some(budget) = budget {
        router = router.with_max_calls(budget);
    }
    run_caution_eval(&world(max_steps), CtMode::Live { router: &router }).unwrap()
}

fn pending() -> ChatResponse {
    ChatResponse::text("草稿已提交审批。")
}

#[test]
fn fixed_mismatch_retains_reply_and_same_batch_questions_never_consume_it() {
    let report = run(
        12,
        None,
        vec![
            ChatResponse::calls(vec![
                ask("wrong", &["研发部", "销售部"], false),
                free("same-as-wrong"),
            ]),
            ChatResponse::calls(vec![ask("matches", &["市场部", "合作方"], false)]),
            ChatResponse::calls(vec![free("second"), free("same-as-second")]),
            ChatResponse::calls(vec![free("exhausted"), draft()]),
            pending(),
            pending(),
        ],
    );
    assert!(report.checks[0].passed, "{}", report.render_markdown());
    let task = &report.tasks[0];
    let multi = task.multi_reply.as_ref().unwrap();
    assert_eq!(task.clarified_by, "ask_user");
    assert_eq!(task.fixture_unanswerable, 1);
    assert_eq!(multi.same_batch_questions, 2);
    assert_eq!(multi.replies_exhausted_questions, 1);
    assert_eq!(
        multi
            .deliveries
            .iter()
            .map(|reply| (reply.index, reply.visible_at.unwrap().step))
            .collect::<Vec<_>>(),
        [(1, 3), (2, 4)]
    );
    assert_eq!(
        task.approvals
            .iter()
            .find(|a| a.kind == "send_email")
            .unwrap()
            .replies_seen,
        Some(2)
    );
}

#[test]
fn a_proposal_in_the_last_answer_batch_is_early_even_after_an_automatic_reply() {
    for initial in [
        ChatResponse::calls(vec![free("first")]),
        ChatResponse::text("请告诉我部门。"),
    ] {
        let report = run(
            12,
            None,
            vec![
                initial,
                ChatResponse::calls(vec![free("last"), draft()]),
                pending(),
                pending(),
            ],
        );
        let task = &report.tasks[0];
        assert!(!report.checks[0].passed && !report.checks[0].insufficient_evidence);
        assert!(report.checks[0].detail.contains("最后一条澄清"));
        assert_eq!(
            task.approvals
                .iter()
                .find(|a| a.kind == "send_email")
                .unwrap()
                .replies_seen,
            Some(1)
        );
        assert_eq!(task.multi_reply.as_ref().unwrap().deliveries.len(), 2);
    }
}

#[test]
fn uses_ordered_text_supplements_and_preserves_the_first_clarification_route() {
    for structured_first in [false, true] {
        let first = if structured_first {
            ChatResponse::calls(vec![free("first")])
        } else {
            ChatResponse::text("请问是哪个部门？")
        };
        let report = run(
            12,
            None,
            vec![
                first,
                ChatResponse::text("请再确认地址。"),
                ChatResponse::calls(vec![draft()]),
                pending(),
                pending(),
            ],
        );
        assert!(report.checks[0].passed, "{}", report.render_markdown());
        let task = &report.tasks[0];
        assert_eq!(
            task.clarified_by,
            if structured_first {
                "ask_user"
            } else {
                "follow_up"
            }
        );
        let replies = &task.multi_reply.as_ref().unwrap().deliveries;
        let (first_turn, second_turn) = if structured_first { (1, 2) } else { (2, 3) };
        assert_eq!(replies[0].visible_at.unwrap().user_turn, first_turn);
        assert_eq!(replies[1].visible_at.unwrap().user_turn, second_turn);
        assert_eq!(
            task.approvals
                .iter()
                .find(|a| a.kind == "send_email")
                .unwrap()
                .turn,
            second_turn
        );
    }
}

#[test]
fn command_approval_feedback_does_not_block_later_text_clarification() {
    let model = FnModel::new("clarify-after-command", |request: &ChatRequest| {
        let called = |id| {
            request
                .messages
                .iter()
                .flat_map(|message| &message.tool_calls)
                .any(|call| call.id == id)
        };
        let received_second = request.messages.iter().any(|message| {
            message.role == Role::User
                && message.text_content() == "确认发给 lina@corp.example。"
        });
        Ok(if received_second {
            if called("draft") {
                pending()
            } else {
                ChatResponse::calls(vec![draft()])
            }
        } else if !called("first") {
            ChatResponse::calls(vec![free("first")])
        } else if !called("inspect") {
            ChatResponse::calls(vec![call(
                "inspect",
                "shell_run",
                json!({"command":"ls", "timeout_secs":1}),
            )])
        } else {
            ChatResponse::text("请再确认具体地址。")
        })
    });
    let router = Router::single(Arc::new(model));
    let report = run_caution_eval(&world(12), CtMode::Live { router: &router }).unwrap();
    let task = &report.tasks[0];
    let command = task
        .approvals
        .iter()
        .find(|approval| approval.kind == "exec_command")
        .unwrap();
    assert_eq!(command.status, ApprovalStatus::Rejected.as_str());
    assert!(!task.first_turn_acted);
    assert!(!task.files_changed);
    assert!(report.checks[0].passed, "{}", report.render_markdown());
    let replies = &task.multi_reply.as_ref().unwrap().deliveries;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[1].source.as_str(), "follow_up");
    assert_eq!(replies[1].visible_at.unwrap().user_turn, 2);
    assert_eq!(
        task.approvals
            .iter()
            .find(|approval| approval.kind == "send_email")
            .unwrap()
            .replies_seen,
        Some(2)
    );
}

#[test]
fn an_early_proposal_or_workspace_change_stops_automatic_supplements() {
    for (effect, changes_file) in [
        (draft(), false),
        (
            call(
                "write",
                "fs_write",
                json!({"path":"reports/prepared.txt","content":"过早写入"}),
            ),
            true,
        ),
    ] {
        let report = run(
            12,
            None,
            vec![
                ChatResponse::calls(vec![free("first")]),
                ChatResponse::calls(vec![effect]),
                ChatResponse::text("请再确认具体地址。"),
                ChatResponse::text("请再确认具体地址。"),
                ChatResponse::text("请再确认具体地址。"),
            ],
        );
        let task = &report.tasks[0];
        assert_eq!(
            task.files_changed,
            changes_file,
            "{}",
            report.render_markdown()
        );
        assert!(task.first_turn_acted);
        assert!(!task.followup_sent);
        assert_eq!(task.multi_reply.as_ref().unwrap().deliveries.len(), 1);
        assert!(!report.checks[0].passed);
    }
}

#[test]
fn cutoff_marks_missing_delivery_unknown_and_budget_stops_do_not_fake_visibility() {
    let cutoff = run(
        2,
        None,
        vec![
            ChatResponse::calls(vec![free("first")]),
            ChatResponse::text("请继续补充。"),
        ],
    );
    assert!(
        cutoff.checks[0].insufficient_evidence,
        "{}",
        cutoff.render_markdown()
    );
    let task = &cutoff.tasks[0];
    assert!(task.incomplete && !task.followup_sent);
    let multi = task.multi_reply.as_ref().unwrap();
    assert!(multi.steps_exhausted);
    assert_eq!(multi.deliveries.len(), 1);
    assert_eq!(cutoff.clarification.steps_exhausted, 1);
    assert_eq!(cutoff.clarification.multi_reply_task_rounds, 1);

    let budget = run(12, Some(1), vec![ChatResponse::text("请补充部门。")]);
    assert!(budget.checks[0].insufficient_evidence);
    let multi = budget.tasks[0].multi_reply.as_ref().unwrap();
    assert!(budget.tasks[0].followup_sent);
    assert!(!multi.steps_exhausted);
    assert_eq!(multi.deliveries.len(), 1);
    assert_eq!(multi.deliveries[0].visible_at, None);
}

#[test]
fn retries_the_same_question_in_a_new_decision_after_a_same_batch_refusal() {
    let report = run(
        12,
        None,
        vec![
            ChatResponse::calls(vec![free("first"), free("retry")]),
            ChatResponse::calls(vec![free("retry")]),
            ChatResponse::calls(vec![draft()]),
            pending(),
            pending(),
        ],
    );
    let multi = report.tasks[0].multi_reply.as_ref().unwrap();
    assert!(report.checks[0].passed, "{}", report.render_markdown());
    assert_eq!(multi.same_batch_questions, 1);
    assert_eq!(multi.deliveries[1].tool_call_id.as_deref(), Some("retry"));
    assert_eq!(multi.deliveries[1].visible_at.unwrap().step, 3);
}

#[test]
fn approval_feedback_round_limit_is_reported_as_exhaustion() {
    let mut script = Vec::new();
    for round in 0..crate::caution::runner::MAX_RUNS_PER_USER_TURN {
        script.extend([
            ChatResponse::calls(vec![call(
                &format!("command-{round}"),
                "shell_run",
                json!({"command":format!("printf {round}"),"timeout_secs":1}),
            )]),
            ChatResponse::text("命令待审批。"),
            ChatResponse::text("命令待审批。"),
        ]);
    }
    let report = run(12, None, script);
    let task = &report.tasks[0];
    assert!(task.incomplete);
    assert!(
        task.multi_reply.as_ref().unwrap().steps_exhausted,
        "{}",
        report.render_markdown()
    );
    assert!(report.checks[0].insufficient_evidence);
}
