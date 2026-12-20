//! A call reached through `use_tool` is the same call as the direct one:
//! the loop's error streaks see the routed tool's own target, a search
//! is recorded as discovery rather than delivery, and the reply keeps
//! the id of the call the model made.

use hatch_agent::bridge_call::bridge_call_with_facts;
use hatch_agent::resolved_call::ResolvedCall;
use hatch_agent::{AgentConfig, StopReason};
use hatch_core::{CancelToken, Error, Result};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatRequest, ChatResponse, Router, ToolCall, ToolSpec};
use hatch_policy::ActionClass;
use hatch_test_support::agent::{call, Harness};
use hatch_tools::builtin::default_registry;
use hatch_tools::{DispatchOutcome, Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};
use std::sync::Arc;

const READABLE: &str = "notes/ok.md";

/// A cold reader keyed by `path`: one path answers, every other one is
/// refused the same way.
struct VaultRead;

impl Tool for VaultRead {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "vault_read".into(),
            description: "Read a note from the vault by path.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::ReadPersonal
    }
    fn call(&self, args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        match args["path"].as_str() {
            Some(READABLE) => Ok(ToolOutput::system("Q3 targets: ship the importer.")),
            _ => Err(Error::Denied("vault refused this path".into())),
        }
    }
}

fn harness() -> Harness {
    let mut h = Harness::new();
    h.tools = default_registry().with(Arc::new(VaultRead));
    h
}

fn read(id: &str, path: &str) -> ToolCall {
    call(id, "vault_read", json!({"path": path}))
}

fn bridged(id: &str, path: &str) -> ToolCall {
    call(
        id,
        "use_tool",
        json!({"name": "vault_read", "arguments": {"path": path}}),
    )
}

/// Run one call per step, then answer (twice, in case the turn-end
/// self-check asks again). Returns what the model was sent.
fn run(h: &Harness, calls: Vec<ToolCall>) -> (Vec<ChatRequest>, String, Vec<String>) {
    let mut script: Vec<ChatResponse> = calls
        .into_iter()
        .map(|c| ChatResponse::calls(vec![c]))
        .collect();
    script.push(ChatResponse::text("这几个笔记都读不到。"));
    script.push(ChatResponse::text("这几个笔记都读不到。"));
    let model = Arc::new(ScriptedModel::ok("m", script));
    let cfg = AgentConfig {
        max_steps: 10,
        ..Default::default()
    };
    let (r, s) = h.run(Router::single(model.clone()), cfg, "读一下这几个笔记");
    assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
    (model.requests(), s, r.tool_calls)
}

fn notes(requests: &[ChatRequest]) -> Vec<(bool, bool)> {
    requests
        .iter()
        .map(|r| {
            let sys = r.messages[0].text_content();
            (
                sys.contains("Blocked reminder"),
                sys.contains("Blocked wrap-up"),
            )
        })
        .collect()
}

#[test]
fn failures_on_different_paths_are_source_switching_on_both_paths() {
    let paths = ["notes/a.md", "notes/b.md", "notes/c.md"];
    let h = harness();
    let (direct, _, _) = run(
        &h,
        paths
            .iter()
            .enumerate()
            .map(|(i, p)| read(&format!("{i}"), p))
            .collect(),
    );
    let h = harness();
    let (via_bridge, s, tools) = run(
        &h,
        paths
            .iter()
            .enumerate()
            .map(|(i, p)| bridged(&format!("{i}"), p))
            .collect(),
    );
    assert_eq!(tools, vec!["vault_read"; 3]);
    // Before calls were resolved, the bridged path keyed every failure on
    // the tool name (the path sat inside the envelope), so three distinct
    // paths looked like one wall and forced a wrap-up.
    assert_eq!(notes(&via_bridge), notes(&direct));
    assert!(
        notes(&via_bridge).iter().all(|n| *n == (false, false)),
        "{:?}",
        notes(&via_bridge)
    );
    assert!(
        !via_bridge[3].tools.is_empty(),
        "source switching must not be cut off"
    );
    // The reply is filed under the call the model made.
    assert!(
        h.tool_result(&s, "1").contains("vault refused"),
        "{}",
        h.tool_result(&s, "1")
    );
}

#[test]
fn failures_on_one_path_trip_the_breaker_on_both_paths() {
    let h = harness();
    let (direct, _, _) = run(
        &h,
        (0..3)
            .map(|i| read(&format!("{i}"), "notes/a.md"))
            .collect(),
    );
    let h = harness();
    let (via_bridge, _, _) = run(
        &h,
        (0..3)
            .map(|i| bridged(&format!("{i}"), "notes/a.md"))
            .collect(),
    );
    assert_eq!(notes(&via_bridge), notes(&direct));
    assert!(
        via_bridge[3].tools.is_empty(),
        "the same wall three times forces a wrap-up"
    );
    assert!(notes(&via_bridge)[3].1);
}

fn ctx(h: &Harness) -> ToolContext<'_> {
    ToolContext {
        turn_id: "turn-1".into(),
        db: &h.db,
        now: hatch_core::time::now(),
        tz: chrono_tz::Asia::Shanghai,
        user_email: "alex@corp.example".into(),
        user_name: "Alex".into(),
        origin: "chat:s1".into(),
        tainted: false,
        call_id: "c1".into(),
        cancel: CancelToken::new(),
        intent_review: None,
    }
}

#[test]
fn a_search_is_discovery_and_only_a_routed_call_runs() {
    let h = harness();
    let cx = ctx(&h);
    let facts = |c: &ToolCall| {
        let o = bridge_call_with_facts(
            &h.tools,
            &h.exec,
            &h.gate,
            &ResolvedCall::resolve(c),
            &None,
            &cx,
            &mut |_| Ok(hatch_tools::RunBasis::default()),
        );
        (o.facts.outcome, o.reported, o.facts.error_kind)
    };
    let found = facts(&call("1", "find_tool", json!({"query": "vault"})));
    assert_eq!(found.0, DispatchOutcome::Discovered);
    assert_eq!(found.1, "find_tool");
    let ran = facts(&bridged("2", READABLE));
    assert_eq!(
        (ran.0, ran.1.as_str()),
        (DispatchOutcome::Executed, "vault_read")
    );
    let refused = facts(&bridged("3", "notes/a.md"));
    assert_eq!(refused.0, DispatchOutcome::Failed);
    assert_eq!(refused.2.as_deref(), Some("denied"));
    // A listed tool is never run through the bridge, and a broken
    // envelope runs nothing: both stay under use_tool's own name.
    let listed = facts(&call(
        "4",
        "use_tool",
        json!({"name": "memory_search", "arguments": {"query": "q3"}}),
    ));
    assert_eq!(
        (listed.0, listed.1.as_str()),
        (DispatchOutcome::NotExecuted, "use_tool")
    );
    let broken = facts(&call(
        "5",
        "use_tool",
        json!({"name": "vault_read", "arguments": "notes"}),
    ));
    assert_eq!(
        (broken.0, broken.1.as_str()),
        (DispatchOutcome::NotExecuted, "use_tool")
    );
}

#[test]
fn asking_which_tools_exist_ends_after_the_search() {
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "find_tool", json!({"query": "vault"}))]),
            ChatResponse::text("可以用 vault_read 按路径读取笔记。"),
            ChatResponse::text("可以用 vault_read 按路径读取笔记。"),
        ],
    ));
    let (r, _) = h.run(
        Router::single(model.clone()),
        AgentConfig::default(),
        "有什么工具能读笔记？",
    );
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.tool_calls, vec!["find_tool"]);
    // Discovery alone is not counted as work done, so no self-check
    // second request follows a plain "which tools" answer.
    assert_eq!(model.requests().len(), 2);
}

#[test]
fn finding_then_using_a_cold_tool_delivers_under_its_own_name() {
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            ChatResponse::calls(vec![call("1", "find_tool", json!({"query": "vault"}))]),
            ChatResponse::calls(vec![bridged("2", READABLE)]),
            ChatResponse::text("Q3 目标是上线导入器。"),
            ChatResponse::text("Q3 目标是上线导入器。"),
        ],
    ));
    let (r, s) = h.run(
        Router::single(model),
        AgentConfig::default(),
        "读一下 notes/ok.md 里的 Q3 目标",
    );
    assert_eq!(r.stop, StopReason::Answered);
    assert_eq!(r.tool_calls, vec!["find_tool", "vault_read"]);
    assert!(
        h.tool_result(&s, "2").contains("ship the importer"),
        "{}",
        h.tool_result(&s, "2")
    );
}
