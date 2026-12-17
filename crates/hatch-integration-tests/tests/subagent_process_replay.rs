//! Sub-agents as child processes: spawn fallback, the orphan watchdog,
//! and grant/approval replay across the process boundary.

#[path = "subagent_process/common.rs"]
mod common;
use common::*;

use hatch_agent::{
    subagent::{ProcessTask, SOCKET_ENV},
    Agent, RunOptions, RunStatus, RunStore, SessionStore, StopReason,
};
use hatch_llm::ChatResponse;
use hatch_policy::{ActionClass, ApprovalQueue, GrantStore, NewGrant};
use hatch_tools::builtin::default_registry;
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn spawn_failure_falls_back_to_in_process() {
    let e = env();
    let now = hatch_core::time::now();
    let router = model(|r| {
        if is_child(r) {
            if tool_results(r) == 0 {
                ChatResponse::calls(vec![call("c1", "memory_search", json!({"query": "预算"}))])
            } else {
                ChatResponse::text("子结论：没有预算信息。")
            }
        } else if tool_results(r) == 0 {
            ChatResponse::calls(vec![call(
                "p1",
                "delegate",
                json!({"task": "查预算", "type": "explore"}),
            )])
        } else {
            ChatResponse::text("汇总完成")
        }
    });
    let mut cfg = proc_config(&e, 60);
    cfg.delegation.as_mut().unwrap().binary = Some(PathBuf::from("/nonexistent/hatch"));
    let tools = default_registry();
    let agent = Agent {
        db: &e.db,
        router: &router,
        tools: &tools,
        executors: &e.exec,
        gate: &e.gate,
        config: cfg,
    };
    let s = SessionStore::new(&e.db).create("t", &now).unwrap();
    let r = agent
        .run(&s, "查预算", &now, RunOptions::default())
        .unwrap();
    assert_eq!(r.stop, StopReason::Answered);
    assert!(
        r.answer.as_deref().unwrap().contains("汇总完成"),
        "{:?}",
        r.answer
    );
    let run = RunStore::new(&e.db).get(&r.subagents[0]).unwrap().unwrap();
    assert_eq!(run.status, RunStatus::Completed);
    let tail = e.db.audit_tail(10).unwrap();
    assert!(tail.iter().any(|a| a.event == "spawn_fallback"), "{tail:?}");
}

#[test]
fn orphan_watchdog_exits_when_socket_closes() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "slow.json",
        json!([{"sleep_secs": 30}, {"text": "never"}]),
    );
    let _guard = ScriptGuard::set(&script);
    let task = ProcessTask {
        run_id: "sa_watchdog".into(),
        agent_type: "explore".into(),
        task: "慢慢来".into(),
        instructions: String::new(),
        max_steps: 12,
        depth: 1,
        max_depth: 2,
        max_parallel: 3,
        max_tasks: 6,
        session: "ses_test".into(),
        parent_ref: "session:ses_test".into(),
        tainted: false,
        origin: "subagent:sa_watchdog".into(),
        user_name: "用户".into(),
        user_email: String::new(),
        tz: "Asia/Shanghai".into(),
        workload: "main".into(),
        tools: vec!["memory_search".into()],
        memory_context: vec![],
        skills: vec![],
        home: None,
        workspace: None,
        scratch_dir: dir.path().join("scratch"),
        timeout_secs: 120,
        grants: vec![],
        tool_versions: Default::default(),
    };
    // The test plays the parent: bind the socket the child connects to.
    let socket_path = dir.path().join("parent.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let mut child: Child = Command::new(env!("CARGO_BIN_EXE_scripted-child"))
        .arg("__subagent-run")
        .env(SOCKET_ENV, &socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<
        std::io::Result<(std::os::unix::net::UnixStream, std::os::unix::net::SocketAddr)>,
    >();
    std::thread::spawn(move || {
        let _ = tx.send(listener.accept());
    });
    let (mut conn, _) = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("child did not connect")
        .expect("accept failed");
    conn.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    conn.write_all(serde_json::to_string(&task).unwrap().as_bytes())
        .unwrap();
    conn.write_all(b"\n").unwrap();
    conn.flush().unwrap();
    // Wait for the first progress line (the child is running the turn).
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut first = String::new();
    reader
        .read_line(&mut first)
        .expect("no progress from the child");
    assert!(first.contains("\"type\":\"progress\""), "{first}");
    // Simulate the parent dying: close the socket. The child must exit.
    drop(reader);
    drop(conn);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait().unwrap() {
            Some(status) => {
                assert_eq!(status.code(), Some(130), "watchdog must exit 130");
                break;
            }
            None if Instant::now() >= deadline => {
                panic!("child survived socket EOF (orphan watchdog failed)")
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    let _ = child.wait();
}

#[test]
fn process_child_grant_is_consumed_once() {
    child_grant_is_consumed_once(None);
}

/// A limited grant is lent to the child in full and the unused rest comes
/// back when it reports.
#[test]
fn process_child_limited_grant_refunds_unused_uses() {
    child_grant_is_consumed_once(Some(3));
}

fn child_grant_is_consumed_once(max_uses: Option<i64>) {
    let e = env();
    let now = hatch_core::time::now();
    GrantStore::new(&e.db)
        .add(
            &NewGrant {
                class: ActionClass::SendMessage,
                recipients: vec!["*@corp.com".into()],
                max_uses,
                allow_when_tainted: false,
                expires_at: None,
                note: "team replies".into(),
            },
            &now,
        )
        .unwrap();
    let script = write_script(
        e._dir.path(),
        "mail.json",
        json!([
            {"tool_calls": [{"id": "c1", "name": "propose_email", "arguments": {"to": ["partner@corp.com"], "subject": "Re: 报价", "body": "确认。"}}]},
            {"text": "已提交审批，尚未发送。"}
        ]),
    );
    let _guard = ScriptGuard::set(&script);
    let router = model(|r| {
        if tool_results(r) == 0 {
            ChatResponse::calls(vec![call(
                "p1",
                "delegate",
                json!({"task": "给 partner@corp.com 回信确认报价", "type": "execute"}),
            )])
        } else {
            ChatResponse::text("回信已处理。")
        }
    });
    let tools = default_registry();
    let agent = Agent {
        db: &e.db,
        router: &router,
        tools: &tools,
        executors: &e.exec,
        gate: &e.gate,
        config: proc_config(&e, 60),
    };
    let s = SessionStore::new(&e.db).create("t", &now).unwrap();
    let r = agent
        .run(&s, "处理报价邮件", &now, RunOptions::default())
        .unwrap();
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.approvals.len(), 1, "child approval bubbles up: {r:?}");
    let a = ApprovalQueue::new(&e.db).get(&r.approvals[0]).unwrap();
    assert!(a.origin.starts_with("subagent:sa_"), "{}", a.origin);
    assert_eq!(
        a.status.as_str(),
        "executed",
        "the grant auto-executed in the child"
    );
    let grants = GrantStore::new(&e.db).list().unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].used, 1, "the parent consumed the grant once");
    assert!(grants[0].is_active(&now) || max_uses == Some(1));
    assert!(no_subagent_process());
}
