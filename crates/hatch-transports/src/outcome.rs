//! Reading back what a turn actually delivered.
//!
//! The agent's `deliver_artifact` tool is approval-gated: when the
//! gate auto-executes it (a grant), the executor runs
//! [`ArtifactStore::deliver`](hatch_artifacts::store::ArtifactStore::deliver)
//! and the tool result in the transcript reads `已执行（<id>）：…`.
//! [`executed_deliveries`] scans a session's transcript for
//! `deliver_artifact` tool calls whose result starts with `已执行`
//! and returns their artifact ids, newest last. The transport uses
//! this to attach the delivery message (with the absolute path) to
//! the outbound reply — the same `store.deliver` entry point, called
//! again idempotently for its message.
//!
//! The `"已执行"` prefix is `hatch-tools`' dispatch format for an
//! executed approval; the coupling is deliberate and documented here
//! rather than hidden. A queued-but-unapproved delivery is *not*
//! returned: the chat must not be told an artifact was delivered
//! before the approval ran.

use hatch_agent::SessionStore;
use hatch_core::Result;
use hatch_store::Db;

/// Artifact ids this session's turn delivered (approval executed).
pub fn executed_deliveries(db: &Db, session: &str) -> Result<Vec<String>> {
    let rows = SessionStore::new(db).transcript(session)?;
    // Map tool call id → (tool name, artifact id) for deliver calls.
    let mut calls: Vec<(String, String)> = Vec::new();
    for row in &rows {
        if row.role != "assistant" {
            continue;
        }
        for call in &row.tool_calls {
            if call.name == "deliver_artifact" {
                if let Some(id) = call.arguments.get("id").and_then(|v| v.as_str()) {
                    calls.push((call.id.clone(), id.to_string()));
                }
            }
        }
    }
    let mut out = Vec::new();
    for row in &rows {
        let Some(call_id) = row.tool_call_id.as_deref() else {
            continue;
        };
        if !row.content.starts_with("已执行") {
            continue;
        }
        if let Some((_, id)) = calls.iter().find(|(cid, _)| cid == call_id) {
            if !out.contains(id) {
                out.push(id.clone());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "../tests/unit/outcome.rs"]
mod tests;
