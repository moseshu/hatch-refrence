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
use hatch_tools::{
    dispatch_call, execute_approved, BrowserClickExecutor, BrowserOpenExecutor, ExecutorRegistry,
    Registry, ToolContext,
};
use serde_json::json;
use std::sync::Arc;

struct Env {
    db: Db,
    reg: Registry,
    exec: ExecutorRegistry,
    gate: Gatekeeper,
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
        reg: add_browser_tools(Registry::new(), broker.clone()),
        exec: ExecutorRegistry::new()
            .with(Arc::new(BrowserOpenExecutor {
                broker: broker.clone(),
            }))
            .with(Arc::new(BrowserClickExecutor { broker })),
        gate: Gatekeeper::new(PolicyConfig::default()),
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
