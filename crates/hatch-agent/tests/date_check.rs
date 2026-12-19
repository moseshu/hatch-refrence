//! Relative dates in the turn loop: the system prompt carries a date
//! reference, and with `date_check` on, an event proposal whose date the
//! user named in no way is returned to the model once instead of being
//! queued. A corrected call, or the same call repeated in a later step,
//! is queued; a copy in the same step is returned too.

use hatch_agent::{Agent, AgentConfig, SessionStore, StopReason};
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_llm::{ChatResponse, Role};
use hatch_policy::ApprovalQueue;
use hatch_test_support::agent::{call, model, Harness};
use serde_json::json;

/// Saturday 2026-12-19, 10:00 in Shanghai.
fn saturday() -> Timestamp {
    parse_rfc3339("2026-12-19T10:00:00+08:00").unwrap()
}

const REQUEST: &str = "下周一上午 10 点帮我约陈工开一小时季度复盘会，放到日历上。";

fn checked() -> AgentConfig {
    AgentConfig {
        date_check: true,
        completeness_check: false,
        ..Default::default()
    }
}

/// A model that proposes `starts` in order, one per step, then answers.
fn proposing(starts: &'static [&'static str]) -> (hatch_llm::Router, hatch_test_support::agent::Seen) {
    model(move |req| {
        let done = req.messages.iter().filter(|m| m.role == Role::Tool).count();
        match starts.get(done) {
            Some(start) => ChatResponse::calls(vec![call(
                &format!("{}", done + 1),
                "propose_event",
                json!({"title": "季度复盘会", "start": start}),
            )]),
            None => ChatResponse::text("日程已提交审批，等你确认。"),
        }
    })
}

fn run(h: &Harness, router: hatch_llm::Router, config: AgentConfig, input: &str) -> (hatch_agent::TurnReport, String) {
    let agent = Agent {
        db: &h.db,
        router: &router,
        tools: &h.tools,
        executors: &h.exec,
        gate: &h.gate,
        config,
    };
    let now = saturday();
    let s = SessionStore::new(&h.db).create("t", &now).unwrap();
    (agent.run_turn(&s, input, &now).unwrap(), s)
}

/// Local start dates of the queued event proposals.
fn queued_dates(h: &Harness) -> Vec<String> {
    ApprovalQueue::new(&h.db)
        .list(None)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == "create_event")
        .map(|a| {
            let at = parse_rfc3339(a.payload["starts_at"].as_str().unwrap()).unwrap();
            at.with_timezone(&chrono_tz::Asia::Shanghai).format("%Y-%m-%d").to_string()
        })
        .collect()
}

#[test]
fn the_system_prompt_spells_out_next_week() {
    let h = Harness::new();
    let (router, seen) = proposing(&[]);
    run(&h, router, AgentConfig::default(), "你好");
    let first = &seen.lock().unwrap()[0];
    let prompt: String = first.messages.iter().map(|m| m.text_content()).collect();
    assert!(
        prompt.contains("this week 周六 12-19 (today), 周日 12-20; next week 周一 12-21, 周二 12-22"),
        "{prompt}"
    );
}

#[test]
fn a_wrong_weekday_is_returned_and_the_corrected_date_is_queued() {
    let h = Harness::new();
    let (router, _) = proposing(&["2026-12-22 10:00", "2026-12-21 10:00"]);
    let (r, s) = run(&h, router, checked(), REQUEST);
    assert_eq!(r.stop, StopReason::Answered);
    let refusal = h.tool_result(&s, "1");
    assert!(refusal.starts_with("ERROR: [date_check]"), "{refusal}");
    assert!(refusal.contains("2026-12-21 周一"), "{refusal}");
    assert_eq!(queued_dates(&h), vec!["2026-12-21"]);
    // The queued result names the day it proposed.
    let queued = h.tool_result(&s, "2");
    assert!(queued.contains("2026-12-21 10:00 (周一)"), "{queued}");
}

#[test]
fn the_same_call_repeated_is_queued() {
    // The user may have meant a shifted day; the model keeps the decision.
    let h = Harness::new();
    let (router, _) = proposing(&["2026-12-22 10:00", "2026-12-22 10:00"]);
    let (r, s) = run(&h, router, checked(), REQUEST);
    assert_eq!(r.stop, StopReason::Answered);
    assert!(h.tool_result(&s, "1").contains("[date_check]"));
    assert_eq!(queued_dates(&h), vec!["2026-12-22"]);
}

#[test]
fn a_copy_in_the_same_step_is_not_let_through() {
    // Both calls were written before the model saw the correction.
    let h = Harness::new();
    let (router, _) = model(|req| {
        if req.messages.iter().any(|m| m.role == Role::Tool) {
            return ChatResponse::text("改期前先确认日期。");
        }
        let wrong = json!({"title": "季度复盘会", "start": "2026-12-22 10:00"});
        ChatResponse::calls(vec![call("1", "propose_event", wrong.clone()), call("2", "propose_event", wrong)])
    });
    let (_, s) = run(&h, router, checked(), REQUEST);
    assert!(h.tool_result(&s, "1").contains("[date_check]"));
    assert!(h.tool_result(&s, "2").contains("[date_check]"));
    assert_eq!(queued_dates(&h), Vec::<String>::new());
}

#[test]
fn runtime_context_around_the_request_names_no_date() {
    // A scheduled run prefixes its trigger time; only the request counts.
    let h = Harness::new();
    let (router, _) = proposing(&["2026-12-19 16:00", "2026-12-21 10:00"]);
    let input = format!("本次定时任务触发时间：2026-12-19 10:00 (周六)，时区 Asia/Shanghai。\n\n{REQUEST}");
    let config = AgentConfig { request_text: Some(REQUEST.into()), ..checked() };
    let (_, s) = run(&h, router, config, &input);
    assert!(h.tool_result(&s, "1").contains("[date_check]"));
    assert_eq!(queued_dates(&h), vec!["2026-12-21"]);
}

#[test]
fn a_request_without_dates_is_not_checked() {
    let h = Harness::new();
    let (router, _) = proposing(&["2027-03-01 09:00"]);
    let (_, s) = run(&h, router, checked(), "帮我约陈工开个周会");
    assert!(!h.tool_result(&s, "1").contains("[date_check]"));
    assert_eq!(queued_dates(&h), vec!["2027-03-01"]);
}

#[test]
fn the_check_is_off_by_default() {
    let h = Harness::new();
    let (router, _) = proposing(&["2026-12-22 10:00"]);
    let config = AgentConfig { completeness_check: false, ..Default::default() };
    let (_, s) = run(&h, router, config, REQUEST);
    assert!(!h.tool_result(&s, "1").contains("[date_check]"));
    assert_eq!(queued_dates(&h), vec!["2026-12-22"]);
}
