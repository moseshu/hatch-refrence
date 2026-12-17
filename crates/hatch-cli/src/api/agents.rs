//! Sub-agent run endpoints: list, show, cancel, pause, resume by run id.
//!
//! Cancellation goes through the daemon process's registry: it owns
//! the child processes (and their kill switches). A run that is still
//! open but lives in another process answers 409. Pausing and resuming
//! go through the same registry (D5): pausing freezes the child in
//! place, resuming continues the same run.

use super::{ApiCtx, ApiError};
use hatch_agent::{ControlOutcome, RunRecord, RunStatus, RunStore};
use hatch_mcp::http_proto::HttpRequest;
use serde_json::{json, Value};

fn run_json(r: &RunRecord) -> Value {
    json!({
        "id": r.id,
        "parent": r.parent,
        "session": r.session,
        "depth": r.depth,
        "agent_type": r.agent_type,
        "task": r.task,
        "status": r.status.as_str(),
        "started_at": r.started_at,
        "finished_at": r.finished_at,
        "steps": r.steps,
        "answer": r.answer,
        "error": r.error,
        "model_calls": r.model_calls,
        "prompt_tokens": r.prompt_tokens,
        "completion_tokens": r.completion_tokens,
        "child_pid": r.child_pid,
    })
}

/// `GET /v1/agents` (query `session`, `limit`, default 20).
pub fn list(ctx: &ApiCtx, req: &HttpRequest) -> Result<(u16, Value), ApiError> {
    let session = req.query_param("session");
    let limit = req
        .query_param("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20usize)
        .clamp(1, 100);
    let runs = RunStore::new(&ctx.app.db).list(session.as_deref(), limit)?;
    Ok((200, json!({"agents": runs.iter().map(run_json).collect::<Vec<_>>()})))
}

/// `GET /v1/agents/{id}`: the run, its progress events and its handoff.
pub fn get(ctx: &ApiCtx, id: &str) -> Result<(u16, Value), ApiError> {
    let store = RunStore::new(&ctx.app.db);
    let run = store.get(id)?.ok_or_else(|| ApiError::not_found("子代理运行"))?;
    let events = store.events(id)?;
    let handoff = store
        .get_handoff(id)?
        .map(|(text, tainted)| json!({"text": text, "tainted": tainted}));
    let mut body = run_json(&run);
    body["events"] = json!(events
        .iter()
        .map(|e| json!({"seq": e.seq, "ts": e.ts, "kind": e.kind, "detail": e.detail}))
        .collect::<Vec<_>>());
    body["handoff"] = handoff.unwrap_or(Value::Null);
    Ok((200, body))
}

/// `POST /v1/agents/{id}/cancel`: kill the child, record cancelled.
/// The kill itself is asynchronous (the monitor loop reaps the child
/// within ~200 ms); 200 with `cancelled: true` means the cancel was
/// accepted. 409 when the run is still open but owned by another
/// process; 200 with `cancelled: false` when it already finished.
pub fn cancel(ctx: &ApiCtx, id: &str) -> Result<(u16, Value), ApiError> {
    let store = RunStore::new(&ctx.app.db);
    let run = store.get(id)?.ok_or_else(|| ApiError::not_found("子代理运行"))?;
    if ctx.app.subagent_registry.cancel(id) {
        let _ = ctx.app.db.audit("subagent", "cancelled", &format!("{id}: API 取消"));
        return Ok((200, json!({"id": id, "cancelled": true, "status": "cancelled"})));
    }
    match run.status {
        RunStatus::Spawned | RunStatus::Running => Err(ApiError::new(
            409,
            "not_owned",
            "该子代理不在本进程运行，无法取消（可能属于另一个进程，或已随父进程退出）。",
        )),
        _ => Ok((200, json!({"id": id, "cancelled": false, "status": run.status.as_str()}))),
    }
}

/// `POST /v1/agents/{id}/pause`: freeze the child in place (D5).
/// 200 with `paused: true` means the run is paused now — including a
/// repeat pause, which is an idempotent no-op. 409 when the run is
/// still open but owned by another process; 200 with `paused: false`
/// when it already finished.
pub fn pause(ctx: &ApiCtx, id: &str) -> Result<(u16, Value), ApiError> {
    let store = RunStore::new(&ctx.app.db);
    let run = store.get(id)?.ok_or_else(|| ApiError::not_found("子代理运行"))?;
    match ctx.app.subagent_registry.pause(id) {
        ControlOutcome::Done | ControlOutcome::Already => {
            let _ = ctx.app.db.audit("subagent", "paused", &format!("{id}: API 暂停"));
            Ok((200, json!({"id": id, "paused": true, "status": "paused"})))
        }
        ControlOutcome::Terminal(status) => Ok((200, json!({"id": id, "paused": false, "status": status.as_str()}))),
        ControlOutcome::NotOwned => match run.status {
            RunStatus::Spawned | RunStatus::Running | RunStatus::Paused => Err(ApiError::new(
                409,
                "not_owned",
                "该子代理不在本进程运行，无法暂停（可能属于另一个进程，或已随父进程退出）。",
            )),
            _ => Ok((200, json!({"id": id, "paused": false, "status": run.status.as_str()}))),
        },
    }
}

/// `POST /v1/agents/{id}/resume`: continue a paused run (D5) from
/// where the pause froze it. Same response shape as [`pause`]:
/// `resumed: true` means the run is running now, including a repeat
/// resume; 409 when it is open but owned by another process.
pub fn resume(ctx: &ApiCtx, id: &str) -> Result<(u16, Value), ApiError> {
    let store = RunStore::new(&ctx.app.db);
    let run = store.get(id)?.ok_or_else(|| ApiError::not_found("子代理运行"))?;
    match ctx.app.subagent_registry.resume(id) {
        ControlOutcome::Done | ControlOutcome::Already => {
            let _ = ctx.app.db.audit("subagent", "resumed", &format!("{id}: API 恢复"));
            Ok((200, json!({"id": id, "resumed": true, "status": "running"})))
        }
        ControlOutcome::Terminal(status) => Ok((200, json!({"id": id, "resumed": false, "status": status.as_str()}))),
        ControlOutcome::NotOwned => match run.status {
            RunStatus::Spawned | RunStatus::Running | RunStatus::Paused => Err(ApiError::new(
                409,
                "not_owned",
                "该子代理不在本进程运行，无法恢复（可能属于另一个进程，或已随父进程退出）。",
            )),
            _ => Ok((200, json!({"id": id, "resumed": false, "status": run.status.as_str()}))),
        },
    }
}

#[cfg(test)]
#[path = "../../tests/unit/api/agents.rs"]
mod tests;
