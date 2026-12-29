//! Deterministic reproduction and regression tests for pending browser
//! submission approval state protection (Scheme B).
//!
//! Runs against `MockSite` and real Chromium through the full tool dispatcher
//! (`gate → approval → executor`). Skipped when Chromium is unavailable.

use chrono::Duration;
use hatch_browser::testkit::{MockSite, HALFWAY};
use hatch_browser::{find_chromium, Broker, BrowserConfig, ClickExpect, ClickKind};
use hatch_core::CancelToken;
use hatch_llm::ToolCall;
use hatch_policy::{ActionClass, ApprovalQueue, ApprovalStatus, Gatekeeper, NewApproval, PolicyConfig};
use hatch_store::Db;
use hatch_tools::browser_exec::ClickPayload;
use hatch_tools::builtin::browser::add_browser_tools;
use hatch_office::office_registry;
use hatch_tools::{
    dispatch_call, execute_approved, BrowserClickExecutor, BrowserOpenExecutor, ExecOutcome,
    ExecutorRegistry, ToolContext,
};
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    env_waiting(std::time::Duration::from_secs(30))
}

/// `patience`: how long a page may take to load or to answer.
fn env_waiting(patience: std::time::Duration) -> Option<Env> {
    if find_chromium(None).is_none() {
        eprintln!("SKIP: no Chromium found");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = BrowserConfig::new(dir.path());
    cfg.allow_loopback = true;
    cfg.ca_bundle = None;
    cfg.nav_timeout = patience;
    let broker = Arc::new(Broker::new(cfg));
    Some(Env {
        db: Db::open_in_memory().unwrap(),
        reg: add_browser_tools(office_registry(), broker.clone()),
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
    let outcome = execute_approved(&e.db, &e.exec, &approval_id, &now)
        .expect("business execution failure returns Ok(ExecOutcome::Failed)");
    match outcome {
        ExecOutcome::Failed(msg) => {
            assert!(
                msg.contains("element_not_found")
                    || msg.contains("找不到该元素")
                    || msg.contains("发生了变化"),
                "unexpected failure message: {msg}"
            );
        }
        other => panic!("expected ExecOutcome::Failed, got: {other:?}"),
    }
    assert_eq!(q.get(&approval_id).unwrap().status, ApprovalStatus::Failed);
    assert!(e.site.submissions_to("/contact").is_empty());
}

/// Regression for P1 audit finding: a `browser_click` navigation approval that
/// was queued *before* the form submit approval must NOT execute and navigate
/// the session away while the form submit approval is still active.
#[test]
fn queued_navigate_click_is_blocked_while_submit_approval_is_pending() {
    let Some(e) = env() else { return };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let other_hits = Arc::new(AtomicUsize::new(0));
    let submit_hits = Arc::new(AtomicUsize::new(0));
    let oh = other_hits.clone();
    let sh = submit_hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(&stream);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).is_err() {
                continue;
            }
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            let body = match path {
                "/other" => {
                    oh.fetch_add(1, Ordering::SeqCst);
                    "<!doctype html><html><body><h1>Other Page</h1></body></html>"
                }
                "/submit" => {
                    sh.fetch_add(1, Ordering::SeqCst);
                    "<!doctype html><html><body><h1>Submitted OK</h1></body></html>"
                }
                _ => {
                    "<!doctype html><html><body><h1>Form</h1>\
                     <a href='/other'>查看详情</a>\
                     <form action='/submit' method='post'><button type='submit'>确认提交</button></form>\
                     </body></html>"
                }
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let mut s = stream;
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let origin = "chat:queued-nav";
    let base = format!("http://127.0.0.1:{port}");
    let open = call(&e, origin, false, "browser_open", json!({"url": format!("{base}/form")}));
    assert!(open.content.starts_with("已执行"), "{}", open.content);
    let session = session_of(&open.content);
    let link_ref = element(&open.content, "查看详情") as u32;
    let submit_ref = element(&open.content, "确认提交");

    // 1. Pre-queue a Navigate click approval on the same session.
    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&e.db);
    let (link_el, link_page) = e.broker.describe(&e.db, &session, link_ref, None).unwrap();
    let nav_payload = serde_json::to_value(ClickPayload {
        session: session.clone(),
        reference: link_ref,
        kind: ClickKind::Navigate,
        expect: ClickExpect {
            page_url: link_page.url,
            element: link_el,
            form: vec![],
        },
        screenshot: None,
    })
    .unwrap();
    let nav_id = q
        .submit(
            &NewApproval {
                turn_id: String::new(),
                idempotency_key: "prequeued-nav-click".into(),
                kind: "browser_click".into(),
                class: ActionClass::FetchWeb,
                title: "浏览器打开链接：「查看详情」".into(),
                preview: "nav".into(),
                payload: nav_payload,
                reasons: vec!["queued link".into()],
                origin: origin.into(),
                ttl: Duration::hours(2),
            },
            &now,
        )
        .unwrap()
        .id()
        .to_string();

    // 2. Queue the form submit approval on the same session.
    let submit = call(&e, origin, true, "browser_click", json!({"session": session, "ref": submit_ref}));
    assert!(submit.content.starts_with("已提交审批"), "{}", submit.content);
    let submit_id = submit.approval_id.unwrap();

    // 3. Approve and attempt to execute the pre-queued Navigate click while Submit is Pending.
    q.decide(&nav_id, true, "ok", &now).unwrap();
    let nav_outcome = execute_approved(&e.db, &e.exec, &nav_id, &now)
        .expect("blocked executor returns Ok(ExecOutcome::Failed)");
    match nav_outcome {
        ExecOutcome::Failed(msg) => {
            assert!(
                msg.contains("[browser_approval_pending]"),
                "expected [browser_approval_pending], got: {msg}"
            );
        }
        other => panic!("expected ExecOutcome::Failed for pre-queued navigate click, got: {other:?}"),
    }
    assert_eq!(q.get(&nav_id).unwrap().status, ApprovalStatus::Failed);
    assert_eq!(other_hits.load(Ordering::SeqCst), 0, "must not navigate to /other");

    // 4. Original submit approval still executes cleanly once.
    q.decide(&submit_id, true, "ok", &now).unwrap();
    let submit_outcome = execute_approved(&e.db, &e.exec, &submit_id, &now).unwrap();
    assert!(matches!(submit_outcome, ExecOutcome::Executed(_)), "{submit_outcome:?}");
    assert_eq!(q.get(&submit_id).unwrap().status, ApprovalStatus::Executed);
    assert_eq!(submit_hits.load(Ordering::SeqCst), 1);
}

/// Regression for P2 audit finding: a naturally expired pending approval
/// (past `expires_at` before `expire_due()` runs) must not keep the session locked.
#[test]
fn naturally_expired_pending_approval_unlocks_without_expire_due() {
    let Some(e) = env() else { return };
    let origin = "chat:natural-expiry";
    let open = call(&e, origin, false, "browser_open", json!({"url": e.site.url("/contact")}));
    let session = session_of(&open.content);

    let past = hatch_core::time::now() - Duration::hours(3);
    let q = ApprovalQueue::new(&e.db);
    let expired_id = q
        .submit(
            &NewApproval {
                turn_id: String::new(),
                idempotency_key: "naturally-expired-submit".into(),
                kind: "browser_click".into(),
                class: ActionClass::BrowserSubmit,
                title: "浏览器提交：「提交」".into(),
                preview: "expired submit".into(),
                payload: json!({"session": session, "ref": 1}),
                reasons: vec!["submit".into()],
                origin: origin.into(),
                ttl: Duration::hours(1),
            },
            &past,
        )
        .unwrap()
        .id()
        .to_string();
    // Status in DB is still Pending (expire_due has NOT run), yet expires_at < now.
    assert_eq!(q.get(&expired_id).unwrap().status, ApprovalStatus::Pending);

    let nav = call(
        &e,
        origin,
        true,
        "browser_open",
        json!({"session": session, "url": e.site.url("/article")}),
    );
    assert!(
        nav.content.starts_with("已执行"),
        "naturally expired pending approval must not keep session locked, got: {}",
        nav.content
    );
}

#[test]
fn executed_browser_submit_adds_result_page_recovery_hint_on_renavigation() {
    let Some(e) = env() else { return };
    let origin = "chat:post-submit-recovery";
    let (session, approval_id, _, _) = queue_contact_submit(&e, origin);
    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&e.db);
    q.decide(&approval_id, true, "ok", &now).unwrap();
    let outcome = execute_approved(&e.db, &e.exec, &approval_id, &now).unwrap();
    assert!(matches!(outcome, ExecOutcome::Executed(_)), "{outcome:?}");

    // Navigating the same session away from the post-submit result page succeeds
    // and includes a non-blocking recovery hint pointing back to approval_status / browser_back.
    let nav = call(
        &e,
        origin,
        true,
        "browser_open",
        json!({"session": session, "url": e.site.url("/contact")}),
    );
    assert!(nav.content.starts_with("已执行"), "{}", nav.content);
    assert!(
        nav.content.contains(&format!("approval_status(id=\"{approval_id}\")")),
        "missing approval_status recovery hint: {}",
        nav.content
    );
    assert!(nav.content.contains("browser_back"), "{}", nav.content);

    // Calling approval_status recovers the full post-submit result page.
    let status = call(&e, origin, true, "approval_status", json!({"id": approval_id}));
    assert!(status.content.contains("已提交。提交后的页面："), "{}", status.content);

    // A fresh session with no prior executed submit gets no recovery hint.
    let fresh = call(&e, origin, false, "browser_open", json!({"url": e.site.url("/article")}));
    assert!(fresh.content.starts_with("已执行"), "{}", fresh.content);
    assert!(!fresh.content.contains("此前已执行浏览器提交审批"), "{}", fresh.content);
}

/// What the site does with a submission.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Site {
    /// It ends the connection without a reply.
    HangsUp,
    /// It takes longer than anyone waits.
    KeepsQuiet,
    /// It begins to answer that all went well, and gets no further.
    StopsHalfway,
    Answers(u16),
}

/// A page to hand something in on, by loading the answer or by a script that
/// stays on the page.
fn request_page(by_script: bool) -> String {
    let script = if by_script {
        "onsubmit=\"event.preventDefault(); fetch('/request', {method: 'POST', body: \
         new URLSearchParams(new FormData(this))}).then(r => { document.querySelector('h1').textContent = \
         'Reply ' + r.status; })\""
    } else {
        ""
    };
    format!(
        "<!doctype html><html><body><h1>Repair request</h1><form action='/request' method='post' {script}>\
         <label>Item <input name='item' type='text'></label><button type='submit'>Hand in</button>\
         </form></body></html>"
    )
}

/// Hands in `item` on that page, up to where it waits for the user.
fn request(e: &Env, item: &str) -> String {
    let origin = "chat:s1";
    let open = call(e, origin, false, "browser_open", json!({"url": e.site.url("/request")}));
    let session = session_of(&open.content);
    let typed = json!({"session": session, "ref": element(&open.content, "Item"), "text": item});
    call(e, origin, true, "browser_type", typed);
    let submit = json!({"session": session, "ref": element(&open.content, "Hand in")});
    call(e, origin, true, "browser_click", submit).approval_id.expect("it waits for the user")
}

fn approve(e: &Env, id: &str) -> ExecOutcome {
    let now = hatch_core::time::now();
    ApprovalQueue::new(&e.db).decide(id, true, "ok", &now).unwrap();
    execute_approved(&e.db, &e.exec, id, &now).unwrap()
}

fn request_env(by_script: bool, site: Site, delay: std::time::Duration) -> Option<Env> {
    let mut e = env_waiting(std::time::Duration::from_secs(5))?;
    e.site = MockSite::with_routes(move |method, _, _| {
        if method != "POST" {
            return Some((200, request_page(by_script)));
        }
        std::thread::sleep(delay);
        match site {
            Site::HangsUp => std::panic::resume_unwind(Box::new("no reply")),
            Site::KeepsQuiet => {
                std::thread::sleep(std::time::Duration::from_secs(9));
                None
            }
            Site::StopsHalfway => {
                Some((200, format!("<html><body><h1>Reply</h1>{HALFWAY}<p>Taken</p></body></html>")))
            }
            Site::Answers(status) => Some((status, "<html><body><h1>Reply</h1></body></html>".into())),
        }
    })
    .unwrap();
    Some(e)
}

/// T09a: once clicked, a submission the site gave no usable answer to may
/// have been taken. It is unknown, and the next one to the site is for the
/// user, however the page sent it.
#[test]
fn a_submission_without_an_answer_is_unknown_and_holds_the_site() {
    for by_script in [false, true] {
        for site in [Site::HangsUp, Site::KeepsQuiet, Site::StopsHalfway, Site::Answers(504)] {
            let case = format!("by_script={by_script} {site:?}");
            let Some(e) = request_env(by_script, site, std::time::Duration::ZERO) else { return };
            let q = ApprovalQueue::new(&e.db);
            let first = request(&e, "one lamp");
            let outcome = approve(&e, &first);
            assert!(matches!(outcome, ExecOutcome::Ambiguous(_)), "{case}: {outcome:?}");
            assert_eq!(q.get(&first).unwrap().status, ApprovalStatus::NeedsReview, "{case}");
            // The browser itself may try a broken connection once more.
            let posted = e.site.submissions_to("/request").len();
            assert!(posted >= 1, "{case}");

            let next = request(&e, "two lamps");
            assert!(q.get(&next).unwrap().reasons.iter().any(|r| r.contains(&first)), "{case}");
            assert!(matches!(approve(&e, &next), ExecOutcome::Reconfirm(_)), "{case}");
            assert_eq!(e.site.submissions_to("/request").len(), posted, "{case}: handed in again");
        }
    }
}

/// An answer that takes its time is waited for, and is one.
#[test]
fn a_submission_with_a_late_answer_is_done() {
    for by_script in [false, true] {
        let late = std::time::Duration::from_millis(1500);
        let Some(e) = request_env(by_script, Site::Answers(200), late) else { return };
        for item in ["one lamp", "two lamps"] {
            let outcome = approve(&e, &request(&e, item));
            assert!(
                matches!(&outcome, ExecOutcome::Executed(page) if page.contains("Reply")),
                "by_script={by_script} {item}: {outcome:?}"
            );
        }
        assert_eq!(e.site.submissions_to("/request").len(), 2);
    }
}

/// A site whose page, once clicked, runs `script` instead of submitting by
/// itself; `submit()` in it sends the form. `/request` answers with
/// `status`, `/count` with 500, and anything else with 200.
fn scripted_env(script: &'static str, status: u16) -> Option<Env> {
    let mut e = env_waiting(std::time::Duration::from_secs(5))?;
    e.site = MockSite::with_routes(move |method, path, _| {
        if method == "POST" {
            let status = match path {
                "/request" => status,
                "/count" => 500,
                _ => 200,
            };
            return Some((status, "{}".into()));
        }
        let handler = format!(
            "onsubmit=\"event.preventDefault(); const form = this; const submit = () => fetch('/request', \
             {{method: 'POST', body: new URLSearchParams(new FormData(form))}}); {script}\""
        );
        Some((200, request_page(false).replace("method='post'", &format!("method='post' {handler}"))))
    })
    .unwrap();
    Some(e)
}

/// The filled in form goes to a draft, and the draft's number to `/request`.
const TWO_STEPS: &str = "fetch('/draft', {method: 'POST', body: new URLSearchParams(new FormData(form))}) \
     .then(r => r.text()).then(() => fetch('/request', {method: 'POST', body: 'id=draft-1'}));";

/// T09a: a page that takes its time to submit, or sends something else
/// first, is not taken to have done so, nor to have done nothing.
#[test]
fn a_submission_nobody_saw_an_answer_to_is_unknown() {
    let cases = [
        ("late", "setTimeout(submit, 1500);", 504, 1),
        ("checked first", "fetch('/check', {method: 'POST', body: 'step=1'}).then(() => setTimeout(submit, 1500));", 504, 1),
        ("later than anyone waits", "setTimeout(submit, 7000);", 200, 0),
        ("checked, then later than anyone waits", "fetch('/check', {method: 'POST', body: 'step=1'}).then(() => setTimeout(submit, 7000));", 200, 0),
        ("never", "", 200, 0),
        ("by the number of a draft", TWO_STEPS, 504, 1),
        // Nothing tells that this has no part in it.
        ("then something else fails", "submit().then(() => fetch('/count', {method: 'POST', body: 'n=1'}));", 200, 1),
        ("while something else fails", "fetch('/count', {method: 'POST', body: 'n=1'}); submit();", 200, 1),
    ];
    for (case, script, status, by_then) in cases {
        let Some(e) = scripted_env(script, status) else { return };
        let q = ApprovalQueue::new(&e.db);
        let first = request(&e, "one lamp");
        let outcome = approve(&e, &first);
        assert!(matches!(outcome, ExecOutcome::Ambiguous(_)), "{case}: {outcome:?}");
        assert_eq!(e.site.submissions_to("/request").len(), by_then, "{case}");

        let next = request(&e, "two lamps");
        assert!(q.get(&next).unwrap().reasons.iter().any(|r| r.contains(&first)), "{case}");
        assert!(matches!(approve(&e, &next), ExecOutcome::Reconfirm(_)), "{case}");
    }
}

/// Seen and answered in full, as was all else the page sent, it is done,
/// however late that was.
#[test]
fn a_late_submission_that_is_answered_is_done() {
    for script in [
        "setTimeout(submit, 1500);",
        "fetch('/check', {method: 'POST', body: 'step=1'}).then(() => setTimeout(submit, 1500));",
        "fetch('/check', {method: 'POST', body: 'step=1'}); submit();",
        TWO_STEPS,
    ] {
        let Some(e) = scripted_env(script, 200) else { return };
        let outcome = approve(&e, &request(&e, "one lamp"));
        assert!(matches!(outcome, ExecOutcome::Executed(_)), "{script}: {outcome:?}");
        assert_eq!(e.site.submissions_to("/request").len(), 1, "{script}");
    }
}

/// The site fails on the submission, and the page then has it shown how that
/// stands. That such a page comes, however it is asked for, settles nothing.
#[test]
fn a_page_shown_after_a_lost_submission_does_not_settle_it() {
    const SHOW: &str = "const show = method => { form.onsubmit = null; form.action = '/status'; form.method = method; \
         form.submit(); };";
    const DRAFT: &str = "fetch('/draft', {method: 'POST', body: new URLSearchParams(new FormData(form))}) \
         .then(() => fetch('/request', {method: 'POST', body: 'id=draft-1'}))";
    for method in ["get", "post"] {
        for by_draft in [true, false] {
            let send = if by_draft { DRAFT } else { "submit()" };
            let script: &'static str = format!("{SHOW} {send}.then(() => show('{method}'));").leak();
            let case = format!("{method} by_draft={by_draft}");
            let Some(e) = scripted_env(script, 504) else { return };
            let first = request(&e, "one lamp");
            let outcome = approve(&e, &first);
            assert!(matches!(outcome, ExecOutcome::Ambiguous(_)), "{case}: {outcome:?}");
            assert_eq!(e.site.submissions_to("/status").len(), usize::from(method == "post"), "{case}");

            let next = request(&e, "two lamps");
            let reasons = ApprovalQueue::new(&e.db).get(&next).unwrap().reasons;
            assert!(reasons.iter().any(|r| r.contains(&first)), "{case}");
            assert!(matches!(approve(&e, &next), ExecOutcome::Reconfirm(_)), "{case}");
            assert_eq!(e.site.submissions_to("/request").len(), 1, "{case}");
        }
    }
}

/// The page goes elsewhere once the site has the form and is still answering
/// it. Whether that answer is already shown by then is left to chance; either
/// way nobody has seen it whole.
#[test]
fn a_submission_left_in_the_middle_of_its_answer_is_unknown() {
    const LEAVE: &str = "method='post' onsubmit=\"fetch('/arrived').then(() => { location.href = '/receipt'; })\"";
    for round in 0..3 {
        let Some(mut e) = env_waiting(std::time::Duration::from_secs(5)) else { return };
        let arrived = AtomicUsize::new(0);
        e.site = MockSite::with_routes(move |method, path, _| {
            if method == "POST" {
                arrived.store(1, Ordering::SeqCst);
                return Some((200, format!("<html><body><h1>Reply</h1>{HALFWAY}</body></html>")));
            }
            // Answered as soon as the form is there.
            for _ in 0..200 {
                if path != "/arrived" || arrived.load(Ordering::SeqCst) == 1 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Some((200, request_page(false).replace("method='post'", LEAVE)))
        })
        .unwrap();
        let first = request(&e, "one lamp");
        let outcome = approve(&e, &first);
        assert!(matches!(outcome, ExecOutcome::Ambiguous(_)), "{round}: {outcome:?}");
        assert_eq!(e.site.submissions_to("/request").len(), 1, "{round}");
        let next = request(&e, "two lamps");
        assert!(matches!(approve(&e, &next), ExecOutcome::Reconfirm(_)), "{round}");
    }
}

/// While the site is slow to answer the form, the page fetches a file from
/// the same address. That file is not the answer.
#[test]
fn a_file_fetched_beside_the_submission_does_not_settle_it() {
    const FETCH: &str = "method='post' onsubmit=\"setTimeout(() => { const a = document.createElement('a'); \
         a.href = '/request'; a.download = 'copy.html'; a.click(); }, 80)\"";
    let Some(mut e) = env_waiting(std::time::Duration::from_secs(6)) else { return };
    let fetched = Arc::new(AtomicUsize::new(0));
    let gets = fetched.clone();
    e.site = MockSite::with_routes(move |method, _, _| {
        if method == "POST" {
            std::thread::sleep(std::time::Duration::from_millis(2400));
            return Some((504, "<html><body>Timed out</body></html>".into()));
        }
        gets.fetch_add(1, Ordering::SeqCst);
        Some((200, request_page(false).replace("method='post'", FETCH)))
    })
    .unwrap();
    let open = call(&e, "chat:s1", false, "browser_open", json!({"url": e.site.url("/request")}));
    e.broker.enable_downloads(&e.db, &session_of(&open.content)).unwrap();
    let first = request(&e, "one lamp");
    let before = fetched.load(Ordering::SeqCst);
    let outcome = approve(&e, &first);
    assert!(matches!(outcome, ExecOutcome::Ambiguous(_)), "{outcome:?}");
    assert!(fetched.load(Ordering::SeqCst) > before, "no file was fetched");
    assert_eq!(e.site.submissions_to("/request").len(), 1);
}

/// The page that comes as the answer submits on by itself.
#[test]
fn a_submission_passed_on_by_the_next_page_ends_with_the_last_one() {
    for (status, done) in [(200, true), (504, false)] {
        let Some(mut e) = env_waiting(std::time::Duration::from_secs(5)) else { return };
        e.site = MockSite::with_routes(move |method, path, _| {
            Some(match (method, path) {
                ("POST", "/request") => (
                    200,
                    "<html><body onload='document.forms[0].submit()'><form action='/final' method='post'>\
                     <input type='hidden' name='id' value='draft-1'></form></body></html>"
                        .into(),
                ),
                ("POST", _) => (status, "<html><body><h1>Reply</h1></body></html>".into()),
                _ => (200, request_page(false)),
            })
        })
        .unwrap();
        let first = request(&e, "one lamp");
        let outcome = approve(&e, &first);
        assert_eq!(e.site.submissions_to("/final").len(), 1, "{status}");
        assert_eq!(matches!(outcome, ExecOutcome::Executed(_)), done, "{status}: {outcome:?}");
        assert_eq!(matches!(outcome, ExecOutcome::Ambiguous(_)), !done, "{status}: {outcome:?}");
    }
}

/// The browser itself would not submit it, so it is not clicked and holds
/// nothing.
#[test]
fn an_incomplete_form_is_not_clicked() {
    let Some(mut e) = env() else { return };
    e.site = MockSite::with_routes(|_, _, _| {
        Some((200, request_page(false).replace("</label>", "</label><label>Room <input name='room' required></label>")))
    })
    .unwrap();
    let outcome = approve(&e, &request(&e, "one lamp"));
    assert!(matches!(&outcome, ExecOutcome::Failed(why) if why.contains("Room")), "{outcome:?}");
    assert!(e.site.submissions_to("/request").is_empty());
    let next = request(&e, "two lamps");
    assert!(ApprovalQueue::new(&e.db).get(&next).unwrap().reasons.iter().all(|r| !r.contains("可能重复")));
}

#[test]
fn a_submission_refused_before_the_click_did_not_run() {
    let Some(e) = env() else { return };
    let origin = "chat:s1";
    let (session, id, name, _) = queue_contact_submit(&e, origin);
    // The page is no longer what the user approved.
    e.broker.type_text(&e.db, &session, name as u32, "somebody else", None).unwrap();
    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&e.db);
    q.decide(&id, true, "ok", &now).unwrap();
    let outcome = execute_approved(&e.db, &e.exec, &id, &now).unwrap();
    assert!(matches!(outcome, ExecOutcome::Failed(_)), "{outcome:?}");
    let key = q.get(&id).unwrap().idempotency_key;
    let ledger = hatch_policy::ActionLedger::new(&e.db);
    assert_eq!(ledger.status(&key).unwrap().as_deref(), Some("failed"), "not a reported error");
    assert!(e.site.submissions_to("/contact").is_empty());
}
