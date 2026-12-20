//! A direct write whose own output is an error envelope did not take
//! effect: its recorded intent is released, not kept as an execution
//! receipt. Output that only mentions an error is still a success.

use hatch_agent::AgentConfig;
use hatch_core::Result;
use hatch_llm::{ChatResponse, ToolSpec};
use hatch_plan::verification::VerificationStore;
use hatch_policy::ActionClass;
use hatch_test_support::agent::{call, model, Harness};
use hatch_tools::builtin::default_registry;
use hatch_tools::{Tool, ToolContext, ToolOutput};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// The verification mode is read from the environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// A direct (no approval) write that returns a fixed output.
struct Ledger {
    name: &'static str,
    output: &'static str,
}

impl Tool for Ledger {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "Record an entry in the team ledger.".into(),
            parameters: json!({"type": "object", "properties": {"entry": {"type": "string"}}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::WriteFile
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        Ok(ToolOutput::system(self.output))
    }
}

const FAILED: Ledger = Ledger {
    name: "ledger_record",
    output: r#"{"isError":true,"content":[{"type":"text","text":"ledger is locked"}]}"#,
};
const SAVED: Ledger = Ledger {
    name: "ledger_note",
    output: r#"Saved. The importer log it describes reads {"isError": true} for empty batches."#,
};

/// Run one turn that calls `tool` once, and return the direct-effect
/// records it left: (phase, output kept as the execution receipt).
fn receipts(tool: &Ledger) -> Vec<(String, String)> {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HATCH_VERIFICATION_MODE", "off");
    let mut h = Harness::new();
    h.tools = default_registry()
        .with(Arc::new(Ledger {
            name: FAILED.name,
            output: FAILED.output,
        }))
        .with(Arc::new(Ledger {
            name: SAVED.name,
            output: SAVED.output,
        }));
    let n = AtomicUsize::new(0);
    let name = tool.name;
    let (router, _seen) = model(move |_| {
        if n.fetch_add(1, Ordering::SeqCst) == 0 {
            ChatResponse::calls(vec![call("1", name, json!({"entry": "Q3 close"}))])
        } else {
            ChatResponse::text("已处理。")
        }
    });
    let cfg = AgentConfig {
        completeness_check: false,
        ..Default::default()
    };
    let (_r, s) = h.run(router, cfg, "把 Q3 结账记一笔");
    assert!(
        h.tool_result(&s, "1").contains(tool.output),
        "{}",
        h.tool_result(&s, "1")
    );
    VerificationStore::new(&h.db)
        .records(&format!("chat:{s}"))
        .unwrap()
        .into_iter()
        .filter(|(key, _, _)| key.starts_with("direct:"))
        .map(|(_, _, record)| (record.phase, record.output))
        .collect()
}

#[test]
fn an_error_envelope_from_a_direct_write_is_not_settled_as_executed() {
    // Before dispatch facts, only an `ERROR:` prefix counted as failure,
    // so this envelope was kept as a successful execution receipt. It is
    // no receipt, and no proof that nothing changed either: the action is
    // held with an unknown outcome, for reconciliation.
    assert_eq!(
        receipts(&FAILED),
        vec![("unknown".to_string(), String::new())]
    );
}

#[test]
fn a_result_that_only_mentions_an_error_is_settled_as_executed() {
    assert_eq!(
        receipts(&SAVED),
        vec![("executed".to_string(), SAVED.output.to_string())]
    );
}
