//! Verification-block self-remediation regression (script models,
//! zero real calls).
//!
//! Baseline pattern (ToolBridge pair 18): a direct state-changing
//! tool runs, the model reports completion before the remaining
//! workflow steps, and the verification gate withholds the answer.
//! With remediation off that block is terminal — the model never
//! learns what evidence was missing. With it on, the gate feeds the
//! missing-evidence list back once, the model gathers new evidence,
//! and the re-check decides.
//!
//! The env switches are process-wide, so every test here serializes
//! on one lock and pins verification to Enforce.

mod common;

use common::{call, Harness};
use hatch_agent::{AgentConfig, StopReason};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatResponse, Role, Router};
use hatch_policy::{ActionClass, Autonomy, PolicyConfig};
use hatch_tools::builtin::default_registry;
use hatch_tools::{Tool, ToolContext, ToolOutput};
use serde_json::json;
use std::sync::{Arc, Mutex};

static ENV_LOCK: Mutex<()> = Mutex::new(());

/// A direct (non-approval) state-changing tool, like a browser
/// submit click that executed without queueing an approval.
struct DirectEvent;

impl Tool for DirectEvent {
    fn spec(&self) -> hatch_llm::ToolSpec {
        hatch_llm::ToolSpec {
            name: "direct_event".into(),
            description: "Create a calendar event directly (test stub)".into(),
            parameters: json!({"type": "object", "properties": {"title": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::WriteCalendar
    }
    fn call(
        &self,
        _args: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> hatch_core::Result<ToolOutput> {
        Ok(ToolOutput::system("created"))
    }
}

fn harness() -> Harness {
    let mut policy = PolicyConfig::default();
    policy.set(ActionClass::WriteCalendar, Autonomy::ActNotify);
    let mut h = Harness::with_policy(policy);
    h.tools = default_registry().with(Arc::new(DirectEvent));
    h
}

fn config(remediation: bool) -> AgentConfig {
    AgentConfig {
        completeness_check: false,
        verification_remediation: remediation,
        ..Default::default()
    }
}

fn direct(id: &str) -> ChatResponse {
    ChatResponse::calls(vec![call(id, "direct_event", json!({"title": "周会"}))])
}

fn readback(id: &str) -> ChatResponse {
    ChatResponse::calls(vec![call(id, "memory_search", json!({"query": "周会"}))])
}

fn run(h: &Harness, model: Arc<ScriptedModel>, cfg: AgentConfig) -> hatch_agent::TurnReport {
    std::env::set_var("HATCH_VERIFICATION_MODE", "enforce");
    std::env::remove_var("HATCH_SEMANTIC_VERIFICATION");
    let (report, _s) = h.run(Router::single(model), cfg, "帮我建个周会并确认");
    report
}

fn remediation_notes(model: &ScriptedModel) -> usize {
    let reqs = model.requests();
    let Some(last) = reqs.last() else { return 0 };
    last.messages
        .iter()
        .filter(|m| m.role == Role::User && m.text_content().contains("System verification check"))
        .count()
}

/// Baseline regression: with remediation off (the default), the
/// block is terminal even though the scripted model would have
/// gathered evidence if given the chance. This pins the pair-18
/// failure mode so the opt-in path below is measured against it.
#[test]
fn blocked_answer_is_terminal_without_remediation() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            readback("2"),
            ChatResponse::text("确认建好了。"),
        ],
    ));
    let r = run(&h, model.clone(), config(false));
    assert!(
        matches!(r.stop, StopReason::VerificationBlocked(_)),
        "{:?}",
        r.stop
    );
    assert_eq!(model.requests().len(), 2, "model got no second chance");
    assert_eq!(remediation_notes(&model), 0);
}

/// Opt-in path: the missing-evidence list goes back once, the model
/// reads back, and the re-check lets the final answer through.
#[test]
fn remediation_feeds_missing_evidence_and_rechecks() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            readback("2"),
            ChatResponse::text("已回读确认，周会建好了。"),
        ],
    ));
    let r = run(&h, model.clone(), config(true));
    assert_eq!(r.stop, StopReason::Answered, "{:?}", r.answer);
    assert_eq!(r.answer.as_deref(), Some("已回读确认，周会建好了。"));
    assert_eq!(remediation_notes(&model), 1, "note injected exactly once");
    assert_eq!(model.requests().len(), 4);
    // The note carries the goal and the missing evidence, as facts.
    let note = model
        .requests()
        .iter()
        .flat_map(|req| req.messages.iter())
        .map(|m| m.text_content())
        .find(|t| t.contains("System verification check"))
        .unwrap();
    assert!(note.contains("帮我建个周会并确认"), "{note}");
    assert!(note.contains("direct_event"), "{note}");
}

/// A bare re-answer after the note is not new evidence: the gate
/// blocks again and the turn ends there (one attempt only).
#[test]
fn bare_reanswer_does_not_discharge_the_block() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            ChatResponse::text("真的建好了。"),
            readback("2"),
            ChatResponse::text("确认建好了。"),
        ],
    ));
    let r = run(&h, model.clone(), config(true));
    assert!(
        matches!(r.stop, StopReason::VerificationBlocked(_)),
        "{:?}",
        r.stop
    );
    assert_eq!(model.requests().len(), 3, "one attempt, then terminal");
}

/// New direct effects after remediation block again; the single
/// attempt does not become a standing exemption.
#[test]
fn new_direct_effect_after_remediation_blocks_again() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            direct("2"),
            ChatResponse::text("两个都建好了。"),
            readback("3"),
            ChatResponse::text("确认都建好了。"),
        ],
    ));
    let r = run(&h, model.clone(), config(true));
    assert!(
        matches!(r.stop, StopReason::VerificationBlocked(_)),
        "{:?}",
        r.stop
    );
    assert_eq!(remediation_notes(&model), 1);
}

/// No headroom, no remediation: with two steps the candidate is the
/// last usable step, so the block stays terminal.
#[test]
fn insufficient_steps_stays_terminal() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let h = harness();
    let model = Arc::new(ScriptedModel::ok(
        "m",
        vec![
            direct("1"),
            ChatResponse::text("建好了。"),
            readback("2"),
            ChatResponse::text("确认建好了。"),
        ],
    ));
    let cfg = AgentConfig {
        max_steps: 2,
        ..config(true)
    };
    let r = run(&h, model.clone(), cfg);
    assert!(
        matches!(r.stop, StopReason::VerificationBlocked(_)),
        "{:?}",
        r.stop
    );
    assert_eq!(remediation_notes(&model), 0);
}
