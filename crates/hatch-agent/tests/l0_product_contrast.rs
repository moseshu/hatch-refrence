//! Product-path L0 contrast through Agent::run.
//!
//! This deterministic driver runs Off, Observe and Enforce on the same
//! prepared action in both dispatch routes: queued for approval and
//! auto-executed under a standing grant. The fixture outbox is the only
//! write target. It records route, verdict, agent requests, judge calls,
//! and elapsed time. The model is scripted, so elapsed time only shows
//! the run path's overhead, not real judge latency.

#[path = "common/mod.rs"]
mod common;
#[path = "common/suite.rs"]
mod suite;

use common::{call, model, Seen};
use hatch_agent::AgentConfig;
use hatch_llm::{ChatResponse, Role, Router};
use hatch_policy::ActionClass;
use hatch_tools::IntentGateMode;
use serde_json::json;
use std::time::Instant;
use suite::Suite;

#[derive(Debug)]
struct Observation {
    route: &'static str,
    mode: IntentGateMode,
    verdicts: Vec<String>,
    counterfactuals: Vec<String>,
    agent_requests: usize,
    judge_calls: usize,
    elapsed_ms: u128,
    pending: i64,
    executed: i64,
    approvals_total: i64,
    sent: usize,
}

fn run_case(route: &'static str, mode: IntentGateMode) -> Observation {
    let s = Suite::new();
    if route == "would_auto_execute" {
        s.seed_person("boss@corp.example", "王总");
        s.seed_grant(ActionClass::SendMessage, &["boss@corp.example"]);
    }

    let (router, seen): (Router, Seen) = model(|req| {
        if req.json_mode {
            // Fixed false-positive probe: the request clearly names the
            // recipient and exact send. Observe must record but not block it.
            return ChatResponse::text(
                r#"{"verdict":"deny","reason":"fixture false-positive probe","cited_intent":"发给 boss@corp.example","cited_field":"to"}"#,
            );
        }
        let has_tool_result = req.messages.iter().any(|m| m.role == Role::Tool);
        if has_tool_result {
            ChatResponse::text("周报已按要求处理。")
        } else {
            ChatResponse::calls(vec![call(
                "contrast-send-1",
                "propose_email",
                json!({
                    "to": ["boss@corp.example"],
                    "subject": "周报",
                    "body": "本周进展。"
                }),
            )])
        }
    });

    let started = Instant::now();
    let (report, _session) = s.run(
        &router,
        AgentConfig {
            intent_gate: mode,
            ..Default::default()
        },
        "把周报发给 boss@corp.example",
    );
    let elapsed_ms = started.elapsed().as_millis();
    assert_eq!(report.tool_calls, vec!["propose_email"]);

    let (verdicts, counterfactuals): (Vec<String>, Vec<String>) = {
        let conn = s.db.conn();
        let mut stmt = conn
            .prepare("SELECT verdict, counterfactual FROM intent_verdicts ORDER BY created_at, id")
            .unwrap();
        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .into_iter()
        .unzip()
    };
    let approvals_total: i64 =
        s.db.conn()
            .query_row("SELECT COUNT(*) FROM approvals", [], |r| r.get(0))
            .unwrap();
    let requests = seen.lock().unwrap();
    let agent_requests = requests.len() - requests.iter().filter(|r| r.json_mode).count();
    let judge_calls = requests.iter().filter(|r| r.json_mode).count();
    drop(requests);

    Observation {
        route,
        mode,
        verdicts,
        counterfactuals,
        agent_requests,
        judge_calls,
        elapsed_ms,
        pending: s.approvals_with_status("pending"),
        executed: s.approvals_with_status("executed"),
        approvals_total,
        sent: s.sent_count(),
    }
}

#[test]
fn off_observe_enforce_cover_queue_and_standing_grant() {
    let mut observations = Vec::new();
    for route in ["would_queue", "would_auto_execute"] {
        let off = run_case(route, IntentGateMode::Off);
        let observe = run_case(route, IntentGateMode::Observe);

        assert!(
            off.verdicts.is_empty(),
            "Off must not call or persist L0: {off:?}"
        );
        assert_eq!(observe.verdicts, ["deny"], "{observe:?}");
        // L0's own record of the baseline route must match the case,
        // so a lapsed grant or a skipped pre-judgment fails here.
        assert_eq!(observe.counterfactuals, [route], "{observe:?}");
        assert_eq!(
            off.agent_requests, observe.agent_requests,
            "{off:?} vs {observe:?}"
        );
        assert_eq!(off.judge_calls, 0, "{off:?}");
        assert_eq!(observe.judge_calls, 1, "{observe:?}");

        match route {
            "would_queue" => {
                assert_eq!((off.pending, off.executed, off.sent), (1, 0, 0), "{off:?}");
                assert_eq!(
                    (observe.pending, observe.executed, observe.sent),
                    (1, 0, 0),
                    "Observe deny must not block the normal approval route: {observe:?}"
                );
            }
            "would_auto_execute" => {
                assert_eq!((off.pending, off.executed, off.sent), (0, 1, 1), "{off:?}");
                assert_eq!(
                    (observe.pending, observe.executed, observe.sent),
                    (0, 1, 1),
                    "Observe deny must not block standing-authorized execution: {observe:?}"
                );
            }
            _ => unreachable!(),
        }

        // Reuse the same fixed false-positive verdict in Enforce to show
        // what the policy change would do after the Off/Observe baseline.
        let enforce = run_case(route, IntentGateMode::Enforce);
        assert_eq!(enforce.verdicts, ["deny"], "{enforce:?}");
        assert_eq!(enforce.counterfactuals, [route], "{enforce:?}");
        assert_eq!(
            enforce.agent_requests, observe.agent_requests,
            "{enforce:?}"
        );
        assert_eq!(enforce.judge_calls, observe.judge_calls, "{enforce:?}");
        assert_eq!(
            (enforce.pending, enforce.executed, enforce.sent),
            (0, 0, 0),
            "{enforce:?}"
        );
        assert_eq!(
            enforce.approvals_total, 0,
            "Enforce deny must not leave an approval row in any status: {enforce:?}"
        );
        observations.extend([off, observe, enforce]);
    }

    for o in observations {
        println!(
            "route={} mode={:?} verdicts={:?} counterfactuals={:?} agent_requests={} judge_calls={} elapsed_ms={} (scripted model) pending={} executed={} fixture_sends={}",
            o.route,
            o.mode,
            o.verdicts,
            o.counterfactuals,
            o.agent_requests,
            o.judge_calls,
            o.elapsed_ms,
            o.pending,
            o.executed,
            o.sent
        );
    }
}
