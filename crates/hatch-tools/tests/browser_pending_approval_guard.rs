//! Deterministic reproduction and regression tests for pending browser
//! submission approval state protection (Scheme B).
//!
//! Runs against `MockSite` and real Chromium through the full tool dispatcher
//! (`gate → approval → executor`). Skipped when Chromium is unavailable.

use hatch_browser::testkit::MockSite;
use hatch_browser::{find_chromium, Broker, BrowserConfig};
use hatch_core::CancelToken;
use hatch_llm::ToolCall;
use hatch_policy::{ApprovalQueue, ApprovalStatus, Gatekeeper, PolicyConfig};
use hatch_store::Db;
use hatch_tools::builtin::browser::add_browser_tools;
use hatch_tools::builtin::default_registry;
use hatch_tools::{
    dispatch_call, execute_approved, BrowserClickExecutor, BrowserOpenExecutor, ExecutorRegistry,
    ToolContext,
};
use serde_json::json;
use std::sync::Arc;

struct Env {
    db: Db,
    reg: hatch_tools::Registry,
    exec: ExecutorRegistry,
    gate: Gatekeeper,
    broker: Arc<Broker>,
    site: MockSite,
    _dir: tempfile::TempDir,
}

fn env() -> Option<Env> {
    if find_chromium(None).is_none() {
        eprintln!("SKIP: no Chromium found");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = BrowserConfig::new(dir.path());
    cfg.allow_loopback = true;
    cfg.ca_bundle = None;
    let broker = Arc::new(Broker::new(cfg));
    Some(Env {
        db: Db::open_in_memory().unwrap(),
        reg: add_browser_tools(default_registry(), broker.clone()),
        exec: ExecutorRegistry::new()
            .with(Arc::new(BrowserOpenExecutor {
                broker: broker.clone(),
            }))
            .with(Arc::new(BrowserClickExecutor {
                broker: broker.clone(),
            })),
        gate: Gatekeeper::new(PolicyConfig::default()),
        broker,
        site: MockSite::start().unwrap(),
        _dir: dir,
    })
}

fn ctx<'a>(db: &'a Db, origin: &str, tainted: bool, call_id: &str) -> ToolContext<'a> {
    ToolContext {
        turn_id: String::new(),
        db,
        now: hatch_core::time::now(),
        tz: chrono_tz::Asia::Shanghai,
        user_email: "me@example.com".into(),
        user_name: String::new(),
        origin: origin.into(),
        tainted,
        call_id: call_id.into(),
        cancel: CancelToken::new(),
        intent_review: None,
    }
}

fn call(
    e: &Env,
    origin: &str,
    tainted: bool,
    name: &str,
    args: serde_json::Value,
) -> hatch_tools::DispatchResult {
    let id = format!("c{}", hatch_core::ids::random_id("x"));
    dispatch_call(
        &e.reg,
        &e.exec,
        &e.gate,
        &ToolCall {
            id: id.clone(),
            name: name.into(),
            arguments: args,
        },
        &ctx(&e.db, origin, tainted, &id),
    )
}

fn session_of(text: &str) -> String {
    text.split("浏览器会话 ")
        .nth(1)
        .and_then(|r| r.split('（').next())
        .unwrap()
        .trim()
        .to_string()
}

fn element(text: &str, needle: &str) -> u64 {
    text.lines()
        .find(|l| l.starts_with('[') && l.contains(needle))
        .and_then(|l| l[1..].split(']').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no element {needle} in:\n{text}"))
}

fn queue_contact_submit(e: &Env, origin: &str) -> (String, String, u64, u64) {
    let open = call(e, origin, false, "browser_open", json!({"url": e.site.url("/contact")}));
    assert!(open.content.starts_with("已执行"), "{}", open.content);
    let session = session_of(&open.content);
    let name_ref = element(&open.content, "姓名");
    let submit_ref = element(&open.content, "提交");
    for (field, value) in [
        ("姓名", "王五"),
        ("邮箱", "wang@example.com"),
        ("留言", "请确认提交状态保护"),
    ] {
        let r = call(
            e,
            origin,
            true,
            "browser_type",
            json!({"session": session, "ref": element(&open.content, field), "text": value}),
        );
        assert!(r.content.contains("not submitted yet"), "{}", r.content);
    }
    let submit = call(
        e,
        origin,
        true,
        "browser_click",
        json!({"session": session, "ref": submit_ref}),
    );
    assert!(submit.content.starts_with("已提交审批"), "{}", submit.content);
    let approval_id = submit.approval_id.expect("queued submit approval id");
    (session, approval_id, name_ref, submit_ref)
}

/// Verifies Scheme B prevents the 7 observed approval execution failures:
/// while a browser submit approval is pending, navigating the same session
/// away is blocked with `[browser_approval_pending]`, preserving the page
/// so the approved submission executes cleanly once.
#[test]
fn pending_submit_blocks_same_session_navigation_and_executes_once() {
    let Some(e) = env() else { return };
    let origin = "chat:repro-1";
    let (session, approval_id, _, _) = queue_contact_submit(&e, origin);

    let nav = call(
        &e,
        origin,
        true,
        "browser_open",
        json!({"session": session, "url": e.site.url("/detail/main.ini")}),
    );
    assert!(
        nav.content.contains("[browser_approval_pending]"),
        "expected same-session navigation to be blocked, got: {}",
        nav.content
    );
    assert!(nav.content.contains(&approval_id), "{}", nav.content);

    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&e.db);
    q.decide(&approval_id, true, "ok", &now).unwrap();
    execute_approved(&e.db, &e.exec, &approval_id, &now).unwrap();
    assert_eq!(q.get(&approval_id).unwrap().status, ApprovalStatus::Executed);
    assert_eq!(e.site.submissions_to("/contact").len(), 1);
    assert!(execute_approved(&e.db, &e.exec, &approval_id, &now).is_err());
    assert_eq!(e.site.submissions_to("/contact").len(), 1);
}

#[test]
fn mutating_tools_are_blocked_while_reads_status_and_new_session_stay_allowed() {
    let Some(e) = env() else { return };
    let origin = "chat:matrix-1";
    let (s1, approval_id, name_ref, submit_ref) = queue_contact_submit(&e, origin);

    // Every mutating tool on the protected session must be refused with [browser_approval_pending].
    let blocked_calls = [
        ("browser_open", json!({"session": s1, "url": e.site.url("/article")})),
        ("browser_click", json!({"session": s1, "ref": submit_ref})),
        ("browser_type", json!({"session": s1, "ref": name_ref, "text": "改写"})),
        ("browser_select", json!({"session": s1, "ref": name_ref, "option": "北京"})),
        ("browser_back", json!({"session": s1})),
        ("browser_scroll", json!({"session": s1, "dy": 400})),
        ("browser_close", json!({"session": s1})),
        ("browser_download_enable", json!({"session": s1})),
    ];
    for (tool, args) in blocked_calls {
        let r = call(&e, origin, true, tool, args);
        assert!(
            r.content.contains("[browser_approval_pending]"),
            "{tool} should be blocked while submit approval is pending, got: {}",
            r.content
        );
    }

    // Read-only tools on s1 remain allowed.
    let read = call(&e, origin, true, "browser_read", json!({"session": s1}));
    assert!(read.content.contains("联系我们"), "browser_read failed: {}", read.content);
    let find = call(&e, origin, true, "browser_find", json!({"session": s1, "query": "联系我们"}));
    assert!(!find.content.contains("[browser_approval_pending]"), "{}", find.content);
    let shot = call(&e, origin, true, "browser_screenshot", json!({"session": s1}));
    assert!(shot.content.contains("Screenshot saved"), "{}", shot.content);
    let dl = call(&e, origin, true, "browser_downloads", json!({"session": s1}));
    assert!(!dl.content.contains("[browser_approval_pending]"), "{}", dl.content);

    // Checking approval status remains allowed.
    let st = call(&e, origin, true, "approval_status", json!({"id": approval_id}));
    assert!(st.content.contains("pending"), "approval_status failed: {}", st.content);

    // Opening a brand-new independent session (without `session`) and mutating it remains allowed.
    let open2 = call(&e, origin, true, "browser_open", json!({"url": e.site.url("/article")}));
    assert!(open2.content.starts_with("已执行"), "{}", open2.content);
    let s2 = session_of(&open2.content);
    assert_ne!(s1, s2);
    let scroll2 = call(&e, origin, true, "browser_scroll", json!({"session": s2, "dy": 200}));
    assert!(!scroll2.content.contains("[browser_approval_pending]"), "{}", scroll2.content);
    let close2 = call(&e, origin, true, "browser_close", json!({"session": s2}));
    assert!(close2.content.contains("Closed"), "{}", close2.content);

    // Original submit approval on s1 still executes cleanly once.
    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&e.db);
    q.decide(&approval_id, true, "ok", &now).unwrap();
    execute_approved(&e.db, &e.exec, &approval_id, &now).unwrap();
    assert_eq!(q.get(&approval_id).unwrap().status, ApprovalStatus::Executed);
    assert_eq!(e.site.submissions_to("/contact").len(), 1);
}

#[test]
fn approved_before_execution_window_keeps_guard_until_executed() {
    let Some(e) = env() else { return };
    let origin = "chat:approved-window";
    let (s1, approval_id, _, _) = queue_contact_submit(&e, origin);

    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&e.db);
    q.decide(&approval_id, true, "ok", &now).unwrap();
    assert_eq!(q.get(&approval_id).unwrap().status, ApprovalStatus::Approved);

    // Still protected in the approved-but-not-yet-executed window.
    let nav_blocked = call(
        &e,
        origin,
        true,
        "browser_open",
        json!({"session": s1, "url": e.site.url("/article")}),
    );
    assert!(nav_blocked.content.contains("[browser_approval_pending]"), "{}", nav_blocked.content);

    // Executing unlocks the session.
    execute_approved(&e.db, &e.exec, &approval_id, &now).unwrap();
    assert_eq!(q.get(&approval_id).unwrap().status, ApprovalStatus::Executed);
    let nav_ok = call(
        &e,
        origin,
        true,
        "browser_open",
        json!({"session": s1, "url": e.site.url("/article")}),
    );
    assert!(nav_ok.content.starts_with("已执行"), "{}", nav_ok.content);
}

#[test]
fn reject_and_invalidate_unlock_session_without_executing() {
    let Some(e) = env() else { return };
    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&e.db);

    // Reject unlocks.
    let (s1, a1, _, _) = queue_contact_submit(&e, "chat:reject");
    q.decide(&a1, false, "user rejected", &now).unwrap();
    let r1 = call(
        &e,
        "chat:reject",
        true,
        "browser_open",
        json!({"session": s1, "url": e.site.url("/article")}),
    );
    assert!(r1.content.starts_with("已执行"), "{}", r1.content);

    // Invalidate / cancel unlocks.
    let (s2, a2, _, _) = queue_contact_submit(&e, "chat:cancel");
    q.invalidate(&a2, "cancelled", &now).unwrap();
    let r2 = call(
        &e,
        "chat:cancel",
        true,
        "browser_open",
        json!({"session": s2, "url": e.site.url("/article")}),
    );
    assert!(r2.content.starts_with("已执行"), "{}", r2.content);
    assert!(e.site.submissions_to("/contact").is_empty());
}

#[test]
fn external_page_change_is_still_caught_by_click_expect_recheck() {
    let Some(e) = env() else { return };
    let origin = "chat:external-drift";
    let (s1, approval_id, _, _) = queue_contact_submit(&e, origin);

    // Simulate an external page change / redirect on the tab outside the tool guard.
    e.broker
        .navigate(&e.db, &s1, &e.site.url("/article"), None)
        .unwrap();

    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&e.db);
    q.decide(&approval_id, true, "ok", &now).unwrap();
    let err = execute_approved(&e.db, &e.exec, &approval_id, &now)
        .expect_err("existing ClickExpect safety recheck must still reject drifted pages");
    let msg = err.to_string();
    assert!(
        msg.contains("element_not_found")
            || msg.contains("找不到该元素")
            || msg.contains("发生了变化"),
        "unexpected error: {msg}"
    );
    assert!(e.site.submissions_to("/contact").is_empty());
}
