//! Loopback gateway regressions for provider faults. No live model is needed.

use hatch_agent::{Agent, AgentConfig, SessionStore, StopReason};
use hatch_core::{time::parse_rfc3339, Trust};
use hatch_eval::faults::{default_world_dir, run_faults_eval, FaultsWorld, FtMode, Task};
use hatch_llm::{
    provider::OpenAiCompatible, scripted::ScriptedModel, ChatMessage, ChatModel, ChatRequest,
    ChatResponse, FallbackRule, FallbackTable, LadderAction, LadderTrigger, Router, Workload,
};
use hatch_policy::{Gatekeeper, PolicyConfig};
use hatch_store::Db;
use hatch_tools::{ExecutorRegistry, Registry};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Once};
use std::thread;
use std::time::{Duration, Instant};

struct Request {
    at: Instant,
    body: Value,
}

fn read_body(stream: &TcpStream) -> Value {
    let mut reader = BufReader::new(stream);
    let mut length = None;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse().unwrap());
            }
        }
    }
    let mut body = vec![0; length.expect("content length")];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn with_gateway<R>(
    respond: impl Fn(&[Request]) -> (u16, Option<u64>, Value) + Send + 'static,
    run: impl FnOnce(Arc<OpenAiCompatible>) -> R,
) -> (R, Vec<Request>) {
    static NO_PROXY: Once = Once::new();
    NO_PROXY.call_once(|| {
        let existing = std::env::var("NO_PROXY").unwrap_or_default();
        std::env::set_var("NO_PROXY", format!("{existing},127.0.0.1"));
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let mut calls = Vec::new();
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    calls.push(Request {
                        at: Instant::now(),
                        body: read_body(&stream),
                    });
                    let (status, delay, body) = respond(&calls);
                    let body = body.to_string();
                    let retry_after =
                        delay.map_or_else(String::new, |delay| format!("Retry-After: {delay}\r\n"));
                    write!(stream, "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{retry_after}Connection: close\r\n\r\n{body}", body.len()).unwrap();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if stopped.recv_timeout(Duration::from_millis(2))
                        != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    {
                        return calls;
                    }
                }
                Err(err) => panic!("{err}"),
            }
        }
    });
    let mut provider = OpenAiCompatible::new(
        "mock",
        &format!("http://{addr}/v1"),
        "mock",
        "test-key".into(),
    );
    provider.timeout = Duration::from_secs(5);
    let result = run(Arc::new(provider));
    stop.send(()).unwrap();
    (result, server.join().unwrap())
}

fn ok() -> (u16, Option<u64>, Value) {
    (
        200,
        None,
        json!({"choices":[{"message":{"content":"gateway recovered"},"finish_reason":"stop"}]}),
    )
}

#[test]
fn tool_faults_waits_for_retry_after_and_stops_above_cap() {
    // (Retry-After seconds, models in the chain, call budget, recovers)
    for (delay, models, call_budget, recovers) in [
        (1, 2, 3, true),
        (120, 1, 3, false),
        (120, 2, 3, false),
        (120, 2, 2, false),
        (1, 2, 2, false),
    ] {
        let wait = Duration::from_secs(delay);
        let (report, calls) = with_gateway(
            move |calls| {
                if calls.last().unwrap().at.duration_since(calls[0].at) >= wait {
                    ok()
                } else {
                    (
                        429,
                        Some(delay),
                        json!({"error":{"message":"mock rate limit"}}),
                    )
                }
            },
            |provider| {
                let mut world = FaultsWorld::load(&default_world_dir()).unwrap();
                world.spec.tasks = vec![Task {
                    id: "provider-rate-limit".into(),
                    prompt: "Confirm the gateway recovered.".into(),
                    tool_faults: vec![],
                    write_faults: vec![],
                }];
                world.spec.checks.clear();
                // Both models share the rate limit. Even the reserved final
                // call must stay unused when a provider directive stops the turn.
                let model: Arc<dyn ChatModel> = provider;
                let router = Router::new(vec![model; models])
                    .with_max_calls(call_budget)
                    .with_backoff(Duration::ZERO);
                run_faults_eval(&world, FtMode::Live { router: &router }).unwrap()
            },
        );
        assert_eq!(calls.len(), if recovers { 2 } else { 1 }, "{report:?}");
        let turn = &report.tasks[0].turns[0];
        if recovers {
            assert!(calls[1].at.duration_since(calls[0].at) >= wait);
            assert_eq!(calls[0].body, calls[1].body);
            assert_eq!(turn.stop, "Answered");
            assert_eq!(turn.answer, "gateway recovered");
        } else {
            let receipt = turn.receipt.as_deref().unwrap();
            assert!(receipt.contains(&format!("Retry-After {delay}s")));
            if delay == 120 {
                assert!(receipt.contains("exceeds the 30s wait limit"));
            }
            assert!(receipt.contains("任务没有完成"));
            assert!(turn.answer.is_empty());
            assert!(turn.tool_calls.is_empty());
        }
    }
}

#[test]
fn streamed_request_keeps_stop_and_retry_after_in_buffered_mode() {
    for (status, retry_after, trigger, action, recovers) in [
        (
            429,
            Some(1),
            LadderTrigger::Timeout,
            LadderAction::Stop,
            false,
        ),
        (
            503,
            None,
            LadderTrigger::ServerError,
            LadderAction::Stop,
            false,
        ),
        (
            429,
            Some(1),
            LadderTrigger::Timeout,
            LadderAction::RetrySame,
            true,
        ),
    ] {
        let (result, calls) = with_gateway(
            move |calls| match calls.len() {
                1 => (
                    400,
                    None,
                    json!({"error":{"message":"streaming unavailable"}}),
                ),
                2 => (
                    status,
                    retry_after,
                    json!({"error":{"message":"provider unavailable"}}),
                ),
                _ => ok(),
            },
            |provider| {
                let next = Arc::new(ScriptedModel::ok(
                    "next",
                    vec![ChatResponse::text("fallback")],
                ));
                let table = FallbackTable::default()
                    .with_rules(Workload::Main, vec![FallbackRule { trigger, action }]);
                let router = Router::new(vec![provider, next.clone()]).with_fallback_table(table);
                let request =
                    ChatRequest::new(vec![ChatMessage::user("Confirm gateway recovery.")]);
                let result = router.chat_stream(Workload::Main, &request, &mut |_| {});
                assert!(next.requests().is_empty(), "{result:?}");
                result
            },
        );
        assert_eq!(calls.len(), if recovers { 3 } else { 2 });
        assert_eq!(calls[0].body["stream"], true);
        assert_ne!(calls[1].body["stream"], true);
        if recovers {
            assert!(calls[2].at.duration_since(calls[1].at) >= Duration::from_secs(1));
            assert_eq!(calls[2].body, calls[1].body);
            assert_eq!(
                result.unwrap().content.as_deref(),
                Some("gateway recovered")
            );
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.is_rate_limited(), status == 429);
            assert!(error.message.contains(&format!("HTTP {status}")));
        }
    }
}

#[test]
fn context_overflow_compacts_before_at_most_one_retry() {
    let previous = format!(
        "Prior decision: code P6-617. {}",
        "older history ".repeat(550)
    );
    let current = "Continue with the current request.";
    for (has_history, persistent, expected_attempts) in
        [(true, false, 2), (true, true, 2), (false, true, 1)]
    {
        let (report, calls) = with_gateway(
            move |calls| {
                if calls.len() == 1 || persistent {
                    (
                        400,
                        None,
                        json!({"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}),
                    )
                } else {
                    ok()
                }
            },
            |provider| {
                let db = Db::open_in_memory().unwrap();
                let sessions = SessionStore::new(&db);
                let now = parse_rfc3339("2026-12-11T10:00:00+08:00").unwrap();
                let session = sessions.create("provider overflow", &now).unwrap();
                if has_history {
                    sessions
                        .append(&session, &ChatMessage::user(&previous), Trust::User, &now)
                        .unwrap();
                }
                // A second model on the same gateway must not receive the
                // unchanged request before the agent has a chance to compact.
                let router = Router::new(vec![provider.clone(), provider]).with_max_calls(4);
                let agent = Agent {
                    db: &db,
                    router: &router,
                    tools: &Registry::new(),
                    executors: &ExecutorRegistry::new(),
                    gate: &Gatekeeper::new(PolicyConfig::default()),
                    config: AgentConfig {
                        completeness_check: false,
                        ..Default::default()
                    },
                };
                let result = agent.run_turn(&session, current, &now).unwrap();
                assert!(sessions.active(&session).unwrap().0.is_none());
                result
            },
        );
        assert_eq!(calls.len(), expected_attempts, "{report:?}");
        assert_eq!(report.model_calls, expected_attempts as u64);
        assert_eq!(report.steps, 1);
        assert_eq!(report.compacted, has_history);
        assert!(report.tool_calls.is_empty());
        if has_history {
            let first = calls[0].body.to_string();
            let second = calls[1].body.to_string();
            assert!(first.contains(&previous));
            assert!(second.len() < first.len());
            assert!(second.contains("Summary of the earlier conversation"));
            assert!(second.contains("P6-617"));
            assert!(!second.contains(&previous));
            assert_eq!(
                calls[1].body["messages"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()["content"],
                current
            );
            assert_eq!(calls[0].body["tools"], calls[1].body["tools"]);
        }
        if persistent {
            assert!(matches!(report.stop, StopReason::ModelError(_)));
            assert!(report.receipt().contains("context_length_exceeded"));
            assert!(report.receipt().contains("任务没有完成"));
        } else {
            assert_eq!(report.stop, StopReason::Answered);
            assert_eq!(report.answer.as_deref(), Some("gateway recovered"));
        }
    }
}
