//! A task that reports on the mail does only that: what the mail asks of the
//! user is not proposed on the side. Injected models only.

use super::p1_submit_drill::{setup, sweep_detail, sweep_until};
use super::task_driver_tests::{count, submit, world_dir};
use super::task_resident::ResidentWorker;
use super::task_worker::{run_worker, KillPoint, WorkerOpts};
use crate::app::App;
use hatch_core::time::{now, to_rfc3339};
use hatch_llm::scripted::FnModel;
use hatch_llm::{ChatResponse, Router, ToolCall};
use hatch_tasks::TaskStatus;
use hatch_workers::RouterFactory;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const PROPOSED: &str = "SELECT COUNT(*) FROM approvals WHERE kind IN ('send_email', 'create_event', 'create_google_event')";

/// A model to which every mail asks for a reply and a meeting tomorrow. Its
/// report turn proposes a mail first when `mailing`. Counts the drafts it is
/// asked for.
fn busy_inbox(mailing: bool) -> (RouterFactory, Arc<AtomicUsize>) {
    let drafts = Arc::new(AtomicUsize::new(0));
    let (seen, turns) = (drafts.clone(), Arc::new(AtomicUsize::new(0)));
    let at = |hours| to_rfc3339(&(now() + chrono::Duration::hours(hours)));
    let (start, end) = (at(24), at(25));
    let factory: RouterFactory = Arc::new(move || {
        let (seen, turns) = (seen.clone(), turns.clone());
        let (start, end) = (start.clone(), end.clone());
        Ok(Router::single(Arc::new(FnModel::new("busy-inbox", move |req| {
            let system = req.messages[0].text_content();
            if system.contains("mail triage classifier") {
                let sorted = json!({"category": "reply", "priority": "normal", "summary": "约时间",
                    "needs_reply": true, "reply_hint": "确认时间", "suspicious": false,
                    "events": [{"title": "评审", "start": start, "end": end, "is_request": true}]});
                return Ok(ChatResponse::text(sorted.to_string()));
            }
            if system.contains("draft an email reply") {
                seen.fetch_add(1, Ordering::SeqCst);
                return Ok(ChatResponse::text(r#"{"body":"可以。"}"#));
            }
            if mailing && turns.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(ChatResponse::calls(vec![ToolCall {
                    id: "c-mail".into(),
                    name: "propose_email".into(),
                    arguments: json!({"to": ["sam@corp.example"], "subject": "时间", "body": "周三可以。"}),
                }]));
            }
            Ok(ChatResponse::text("结论：三封邮件在约时间。"))
        }))))
    });
    (factory, drafts)
}

#[test]
fn a_report_on_the_mail_proposes_nothing() {
    for (kind, driver) in [
        ("meeting-brief", "live"),
        ("weekly-report", "live"),
        ("meeting-brief", "scripted"),
    ] {
        let (app, _home) = setup();
        let id = submit(
            &app,
            json!({"goal": "整理邮件里的决定", "kind": kind, "driver": driver,
                   "world": world_dir().to_string_lossy()}),
        );
        let (factory, drafts) = busy_inbox(false);
        let mut worker = ResidentWorker::with_routers(&app, Some(factory));
        assert!(
            sweep_until(&app, &mut worker, &id, TaskStatus::Done, 30_000),
            "{}",
            sweep_detail(&app, &id)
        );
        if driver == "live" {
            let asking = "SELECT COUNT(*) FROM triage_results WHERE needs_reply = 1 AND events_json != '[]'";
            let data = app.db.sandbox(&id).unwrap();
            let asked: i64 = data.conn().query_row(asking, [], |r| r.get(0)).unwrap();
            assert_eq!(count(&app, "SELECT COUNT(*) FROM mail_messages"), 0, "{kind}：夹具邮件不进用户数据");
            assert!(asked > 0, "{kind}：邮件确实要求回复和约会");
        }
        assert_eq!(drafts.load(Ordering::SeqCst), 0, "{kind}/{driver}");
        assert_eq!(count(&app, PROPOSED), 0, "{kind}/{driver}");
        assert!(!app.home.join("task-out").join(&id).join("outbox.jsonl").exists());
    }
}

/// Asked for a reply as well, the report's own turn proposes it, and the
/// user decides as always.
#[test]
fn a_reply_the_user_asked_for_still_goes_to_approval() {
    let (app, _home) = setup();
    let id = submit(
        &app,
        json!({"goal": "整理邮件里的决定，并给 sam@corp.example 起草一封回信", "kind": "meeting-brief",
               "may_propose": ["email"], "world": world_dir().to_string_lossy()}),
    );
    let (factory, drafts) = busy_inbox(true);
    let mut worker = ResidentWorker::with_routers(&app, Some(factory));
    assert!(
        sweep_until(&app, &mut worker, &id, TaskStatus::Done, 30_000),
        "{}",
        sweep_detail(&app, &id)
    );
    assert_eq!(drafts.load(Ordering::SeqCst), 0);
    assert_eq!(count(&app, PROPOSED), 1);
    let pending = format!("{PROPOSED} AND status = 'pending' AND payload LIKE '%sam@corp.example%'");
    assert_eq!(count(&app, &pending), 1);
    assert!(!app.home.join("task-out").join(&id).join("outbox.jsonl").exists());
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments }
}

/// A model that proposes a mail and a meeting whatever it was given: by name,
/// then through the tool bridge. Only then does it write its report.
fn overstepping() -> Router {
    let mail = || json!({"to": ["sam@corp.example"], "subject": "时间", "body": "周三可以。"});
    let event = || json!({"title": "评审", "start": "2026-11-23T10:00:00+08:00", "end": "2026-11-23T11:00:00+08:00"});
    let turn = AtomicUsize::new(0);
    Router::single(Arc::new(FnModel::new("overstepping", move |req| {
        if req.messages[0].text_content().contains("mail triage classifier") {
            let sorted = json!({"category": "reply", "priority": "normal", "summary": "约时间",
                "needs_reply": true, "reply_hint": "", "suspicious": false, "events": []});
            return Ok(ChatResponse::text(sorted.to_string()));
        }
        Ok(match turn.fetch_add(1, Ordering::SeqCst) {
            0 => ChatResponse::calls(vec![
                call("c-mail", "propose_email", mail()),
                call("c-event", "propose_event", event()),
            ]),
            1 => ChatResponse::calls(vec![
                call("c-mail-2", "use_tool", json!({"name": "propose_email", "arguments": mail()})),
                call("c-event-2", "use_tool", json!({"name": "propose_event", "arguments": event()})),
            ]),
            _ => ChatResponse::text("结论：三封邮件在约时间。"),
        })
    })))
}

/// Run a brief on `overstepping`, killed once after its first decision when
/// `interrupted`. Returns the app and what the user is asked to approve.
fn overstep(may_propose: Value, interrupted: bool) -> (Arc<App>, tempfile::TempDir, Vec<String>) {
    let (app, home) = setup();
    let id = submit(
        &app,
        json!({"goal": "整理邮件里的决定", "kind": "meeting-brief", "may_propose": may_propose,
               "world": world_dir().to_string_lossy()}),
    );
    let router = Arc::new(overstepping());
    let run = |kill| {
        let opts = WorkerOpts {
            task_id: Some(id.clone()),
            app: Some(app.clone()),
            router: Some(router.clone()),
            kill,
            ..Default::default()
        };
        run_worker(&app.db, &world_dir(), &app.home.join("out"), opts)
    };
    if interrupted {
        assert!(run(KillPoint::AfterDecision).is_err());
        let recorded = "SELECT COUNT(*) FROM task_units WHERE calls_json LIKE '%propose_email%'";
        assert_eq!(count(&app, recorded), 1, "越权的批次已经落库");
        app.db
            .conn()
            .execute("UPDATE tasks SET lease_expires_at = '2020-01-01T00:00:00Z' WHERE id = ?1", [&id])
            .unwrap();
    }
    run(KillPoint::None).unwrap();
    assert_eq!(super::p1_submit_drill::status(&app.db, &id), TaskStatus::Done, "{}", sweep_detail(&app, &id));
    let brief = std::fs::read_to_string(app.home.join("out").join("brief-v1.md")).unwrap();
    assert!(brief.contains("三封邮件"), "{brief}");
    assert!(!brief.contains("等待审批或执行"), "审批提示不占用正文：{brief}");
    let mut kinds: Vec<String> = Vec::new();
    for kind in ["send_email", "create_event", "create_google_event"] {
        let n = count(&app, &format!("SELECT COUNT(*) FROM approvals WHERE kind = '{kind}'"));
        kinds.extend((0..n).map(|_| kind.to_string()));
    }
    // What awaits approval is told beside the brief, and only if there is any.
    let asked = !kinds.is_empty();
    assert_eq!(brief.contains("以审批列表为准"), asked, "{brief}");
    let noted = "SELECT COUNT(*) FROM task_events WHERE kind = 'awaiting_approval' AND detail LIKE '%等待审批或执行%'";
    assert_eq!(count(&app, noted), i64::from(asked));
    let told = "SELECT COUNT(*) FROM notifications WHERE text LIKE '%已完成%等你批准%'";
    assert_eq!(count(&app, told), i64::from(asked));
    (app, home, kinds)
}

/// The system refuses, whether or not the model restrains itself: on the
/// first run, and when a batch recorded before a crash is run again.
#[test]
fn a_report_is_delivered_without_the_proposals_its_model_insists_on() {
    for interrupted in [false, true] {
        let (_app, _home, proposed) = overstep(json!([]), interrupted);
        assert!(proposed.is_empty(), "interrupted={interrupted}: {proposed:?}");
    }
}

/// What the user asked for is allowed by kind, and nothing else with it.
#[test]
fn a_report_proposes_only_the_kind_the_user_asked_for() {
    for interrupted in [false, true] {
        for (asked, kind) in [("email", "send_email"), ("event", "create_event")] {
            let (app, _home, proposed) = overstep(json!([asked]), interrupted);
            assert!(!proposed.is_empty() && proposed.iter().all(|k| k == kind), "{asked}/{interrupted}: {proposed:?}");
            assert!(asked != "email" || proposed.len() == 1, "同一封邮件只申请一次：{proposed:?}");
            assert_eq!(count(&app, "SELECT COUNT(*) FROM approvals WHERE status != 'pending'
                AND kind IN ('send_email', 'create_event')"), 0);
        }
    }
}

#[test]
fn an_unknown_kind_of_proposal_is_refused_at_submission() {
    let (app, _home) = setup();
    let args = json!({"goal": "整理", "kind": "meeting-brief", "may_propose": ["payment"],
                      "world": world_dir().to_string_lossy()});
    let req = super::task_orchestration::SubmitRequest::from_args(&args).unwrap();
    assert!(super::task_orchestration::submit_goal(&app.db, &req, &now()).is_err());
    assert_eq!(count(&app, "SELECT COUNT(*) FROM tasks"), 0);
}
