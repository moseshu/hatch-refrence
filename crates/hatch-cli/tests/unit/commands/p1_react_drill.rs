//! P1 acceptance drill (c): an unseen web page read through a
//! bounded ReAct step inside a durable task. The page is served
//! locally by an in-test TCP listener, with a fact the scripted
//! model cannot know in advance (a fresh token baked into the page
//! per run). The fetch goes through `web_fetch` with the test-only
//! local seam (`HATCH_WEB_FETCH_ALLOW_LOCAL=1`); the research
//! artifact must contain the fact and the page URL as evidence.
//! No real site, no real login, no real model.

use super::react_script::react_script_router;
use super::p1_submit_drill::{only_task, run_chat_submit, setup, sweep_detail, sweep_until, EnvGuard};
use crate::commands::task_resident::ResidentWorker;
use hatch_tasks::{TaskStatus, TaskStore};
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Serve `body` on 127.0.0.1 (an ephemeral port) until `stop` is
/// set or the request budget runs out. Returns the URL. Each
/// request is answered with a minimal HTTP/1.1 200 + Content-Length.
fn serve_local(body: String, stop: Arc<AtomicBool>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut served = 0;
        while !stop.load(Ordering::SeqCst) && served < 8 {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    served += 1;
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0u8; 4096];
                    let mut req = Vec::new();
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                req.extend_from_slice(&buf[..n]);
                                if req.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    format!("http://127.0.0.1:{port}/special.html")
}

#[test]
fn react_reads_unseen_local_page_and_reports_the_fact() {
    // The token is fresh per run, but it must not look like a
    // secret: a raw nanos timestamp is a 19-digit number, and about
    // 1 run in 6 it passes the Luhn bank-card check (or the 18-digit
    // national-id checksum) in `hatch_core::secrets` — the artifact
    // write is then denied by the policy gate and the task fails
    // instead of blocking on its approval (CI run 43733768095).
    // Two hex halves split by a hyphen keep every digit run under
    // 8, so no card/id pattern can match, while the token stays
    // unique per run and unknown to the scripted model in advance.
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let token = format!("杏仁酥-{:x}-{:x}", nanos >> 32, nanos & 0xffff_ffff);
    let page = format!(
        "<html><body><h1>本周特价</h1><p>本周特价甜点是{token}，售价 18 元。</p></body></html>"
    );
    let stop = Arc::new(AtomicBool::new(false));
    let url = serve_local(page, stop.clone());
    let _guard = EnvGuard::set(&[("HATCH_WEB_FETCH_ALLOW_LOCAL", std::path::Path::new("1"))]);
    let (app, _home) = setup();
    let goal = format!("打开 {url}，找出本周特价甜点的名称和价格，写成调研简报");
    let report = run_chat_submit(
        &app,
        &goal,
        json!({
            "goal": goal.clone(),
            "observe": true,
        }),
    );
    assert_eq!(report.stop, hatch_agent::StopReason::Answered);
    let task_id = only_task(&app);
    let task = TaskStore::new(&app.db).get(&task_id).unwrap().unwrap();
    assert_eq!(task.kind, "react");
    // Production has no scripted fallback: the drill injects its
    // stand-in model through the router factory.
    let mut worker =
        ResidentWorker::with_routers(&app, Some(Arc::new(move || Ok(react_script_router(&goal)))));
    // The artifact write executes at once under ActNotify (a0d32b4),
    // so the resident worker runs the task straight to done — the
    // research write needs no approval pause.
    assert!(
        sweep_until(&app, &mut worker, &task_id, TaskStatus::Done, 30_000),
        "任务应完成；{}",
        sweep_detail(&app, &task_id)
    );
    let out_dir = app.home.join("task-out").join(&task_id);
    let research = std::fs::read_to_string(out_dir.join("research-v1.md")).unwrap();
    assert!(
        research.contains(&token),
        "调研简报应含页面上的事实（{token}）：\n{research}"
    );
    assert!(
        research.contains(&url),
        "调研简报应以页面 URL 作证据：\n{research}"
    );
    stop.store(true, Ordering::SeqCst);
}
