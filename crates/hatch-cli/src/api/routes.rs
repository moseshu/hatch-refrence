//! Route table for the product API.
//!
//! One match arm per endpoint; handlers live in the resource modules
//! ([`super::sessions`], [`super::memory`], …). A path that matches a
//! known route shape with the wrong method gets 405 instead of 404.

use super::{
    agents, approvals, artifacts, chat, inference, jobs, json_body, memory, questions, resources,
    sessions, system, task_write, tasks, ApiCtx, ApiError,
};
use hatch_mcp::http_proto::HttpRequest;
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_scheduler::JobStore;
use serde_json::{json, Value};

/// What a request must present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Nothing: a liveness probe, or a link that is its own credential.
    Public,
    /// Any valid credential.
    Read,
    /// A credential with the `write` scope.
    Write,
}

/// Every endpoint and the access it needs: the one list the server
/// authorizes by, 405 detection reads and CI compares with the published
/// contract (`scripts/check_api_contract.py`). [`dispatch_json`] has one
/// arm per row.
pub const ROUTES: &[(&str, &str, Access)] = &[
    ("GET", "/v1/health", Access::Public),
    ("GET", "/v1/ready", Access::Read),
    ("GET", "/v1/capabilities", Access::Read),
    ("GET", "/v1/status", Access::Read),
    ("GET", "/v1/tasks", Access::Read),
    ("GET", "/v1/tasks/{id}", Access::Read),
    ("GET", "/v1/tasks/{id}/events", Access::Read),
    ("POST", "/v1/tasks", Access::Write),
    ("POST", "/v1/tasks/{id}/cancel", Access::Write),
    ("POST", "/v1/tasks/{id}/pause", Access::Write),
    ("POST", "/v1/tasks/{id}/resume", Access::Write),
    ("POST", "/v1/tasks/{id}/command", Access::Write),
    ("POST", "/v1/sessions", Access::Write),
    ("GET", "/v1/sessions", Access::Read),
    ("GET", "/v1/sessions/{id}", Access::Read),
    ("DELETE", "/v1/sessions/{id}", Access::Write),
    ("POST", "/v1/sessions/{id}/messages", Access::Write),
    ("POST", "/v1/sessions/{id}/cancel", Access::Write),
    ("GET", "/v1/agents", Access::Read),
    ("GET", "/v1/agents/{id}", Access::Read),
    ("POST", "/v1/agents/{id}/cancel", Access::Write),
    ("POST", "/v1/agents/{id}/pause", Access::Write),
    ("POST", "/v1/agents/{id}/resume", Access::Write),
    ("POST", "/v1/sessions/{id}/fork", Access::Write),
    ("POST", "/v1/sessions/{id}/rewind", Access::Write),
    ("GET", "/v1/memory/search", Access::Read),
    ("POST", "/v1/memory/claims", Access::Write),
    ("GET", "/v1/memory/claims/{id}", Access::Read),
    ("GET", "/v1/memory/people", Access::Read),
    ("GET", "/v1/memory/people/{email}", Access::Read),
    ("GET", "/v1/approvals", Access::Read),
    ("GET", "/v1/approvals/{id}", Access::Read),
    ("POST", "/v1/approvals/{id}/approve", Access::Write),
    ("POST", "/v1/approvals/{id}/deny", Access::Write),
    ("GET", "/v1/questions", Access::Read),
    ("POST", "/v1/questions/{id}/answer", Access::Write),
    ("GET", "/v1/jobs", Access::Read),
    ("POST", "/v1/jobs", Access::Write),
    ("GET", "/v1/jobs/{id}", Access::Read),
    ("PATCH", "/v1/jobs/{id}", Access::Write),
    ("DELETE", "/v1/jobs/{id}", Access::Write),
    ("POST", "/v1/jobs/{id}/run", Access::Write),
    ("GET", "/v1/jobs/{id}/runs", Access::Read),
    ("POST", "/v1/artifacts", Access::Write),
    ("GET", "/v1/artifacts/quota", Access::Read),
    ("GET", "/v1/artifacts/{id}", Access::Read),
    ("DELETE", "/v1/artifacts/{id}", Access::Write),
    ("GET", "/v1/artifacts/{id}/shares", Access::Read),
    ("POST", "/v1/artifacts/{id}/share", Access::Write),
    ("POST", "/v1/artifacts/{id}/revoke", Access::Write),
    ("GET", "/v1/shared/{token}", Access::Public),
    ("GET", "/v1/inference/usage", Access::Read),
    ("GET", "/v1/skills", Access::Read),
    ("GET", "/v1/connectors", Access::Read),
    ("GET", "/v1/connectors/{name}", Access::Read),
    ("GET", "/v1/goals", Access::Read),
    ("POST", "/v1/goals", Access::Write),
    ("GET", "/v1/goals/{id}", Access::Read),
    ("GET", "/v1/feed", Access::Read),
    ("GET", "/v1/ideas", Access::Read),
];

/// Whether `segments` have the shape of `pattern`; `{…}` stands for any
/// one segment.
fn matches_shape<S: AsRef<str>>(pattern: &str, segments: &[S]) -> bool {
    let mut parts = pattern.split('/').skip(1);
    segments.iter().all(|s| parts.next().is_some_and(|p| p.starts_with('{') || p == s.as_ref()))
        && parts.next().is_none()
}

/// The access a request needs. Public is decided on the path exactly as
/// sent, for any method: another spelling of a public path is not public.
/// A request no row describes is refused later, but it authenticates like
/// any other first.
pub fn required_access(method: &str, path: &str) -> Access {
    let raw: Vec<&str> = path.split('/').skip(1).collect();
    if ROUTES.iter().any(|(_, p, a)| *a == Access::Public && matches_shape(p, &raw)) {
        return Access::Public;
    }
    let segments = path_segments(path).unwrap_or_default();
    ROUTES
        .iter()
        .find(|(m, p, a)| *a != Access::Public && *m == method && matches_shape(p, &segments))
        .map_or(if method == "GET" { Access::Read } else { Access::Write }, |(_, _, a)| *a)
}

/// The path split into percent-decoded segments. Splitting comes first,
/// so an encoded slash can never add a segment; it is refused instead,
/// like the other names that mean something to a file system, because
/// some ids name a directory. `+` is an ordinary character in a path.
pub(crate) fn path_segments(path: &str) -> Result<Vec<String>, ApiError> {
    path.split('/').filter(|s| !s.is_empty()).map(decode_segment).collect()
}

fn decode_segment(raw: &str) -> Result<String, ApiError> {
    let refused = || ApiError::bad_request("路径参数的编码无效，或含有不允许的字符");
    let mut bytes = Vec::with_capacity(raw.len());
    let mut rest = raw.bytes();
    while let Some(b) = rest.next() {
        if b != b'%' {
            bytes.push(b);
            continue;
        }
        let mut digit = || rest.next().and_then(|d| char::from(d).to_digit(16));
        let (Some(high), Some(low)) = (digit(), digit()) else {
            return Err(refused());
        };
        bytes.push((high * 16 + low) as u8);
    }
    let text = String::from_utf8(bytes).map_err(|_| refused())?;
    if text == "." || text == ".." || text.contains(['/', '\\']) || text.contains(char::is_control) {
        return Err(refused());
    }
    Ok(text)
}

/// The session id when this request is an SSE chat turn:
/// `POST /v1/sessions/{id}/messages` with
/// `Accept: text/event-stream`. The server hands the stream to the
/// chat handler instead of the JSON dispatcher.
pub fn chat_stream_session(req: &HttpRequest) -> Option<String> {
    if req.method != "POST" {
        return None;
    }
    let accept = req.header("accept").unwrap_or("");
    if !accept.contains("text/event-stream") {
        return None;
    }
    // An undecodable path is left to the JSON dispatcher, which refuses it.
    let segments = path_segments(&req.path).ok()?;
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    match segments.as_slice() {
        ["v1", "sessions", id, "messages"] => Some(id.to_string()),
        _ => None,
    }
}

/// The task id + resume cursor when this request is a task-events
/// SSE stream: `GET /v1/tasks/{id}/events` with
/// `Accept: text/event-stream`. The server hands the stream to the
/// task handler instead of the JSON dispatcher. The cursor is the
/// `Last-Event-ID` header when present, else `?after=`, else 0.
pub fn tasks_stream(req: &HttpRequest) -> Option<(String, i64)> {
    if req.method != "GET" {
        return None;
    }
    let accept = req.header("accept").unwrap_or("");
    if !accept.contains("text/event-stream") {
        return None;
    }
    let segments = path_segments(&req.path).ok()?;
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    match segments.as_slice() {
        ["v1", "tasks", id, "events"] => {
            let after = req
                .header("last-event-id")
                .and_then(|v| v.trim().parse::<i64>().ok())
                .or_else(|| req.query_param("after").and_then(|v| v.parse::<i64>().ok()))
                .unwrap_or(0);
            Some((id.to_string(), after))
        }
        _ => None,
    }
}

/// Route one JSON request. Returns the HTTP status and body. The caller
/// has authorized it; `may_write` is what its credential allows, for the
/// endpoint that reports it.
pub fn dispatch_json(
    ctx: &ApiCtx,
    req: &HttpRequest,
    may_write: bool,
) -> Result<(u16, Value), ApiError> {
    let segments = path_segments(&req.path)?;
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    let m = req.method.as_str();
    match (m, segments.as_slice()) {
        ("GET", ["v1", "health"]) => Ok((200, json!({"status": "ok"}))),
        ("GET", ["v1", "ready"]) => system::ready(ctx),
        ("GET", ["v1", "capabilities"]) => system::capabilities(ctx, may_write),
        ("GET", ["v1", "status"]) => status(ctx),
        ("GET", ["v1", "tasks"]) => tasks::list(ctx, req),
        ("GET", ["v1", "tasks", id]) => tasks::get(ctx, id),
        ("GET", ["v1", "tasks", id, "events"]) => tasks::events(ctx, req, id),
        ("POST", ["v1", "tasks"]) => task_write::create(ctx, req),
        ("POST", ["v1", "tasks", id, "cancel"]) => tasks::cancel(ctx, req, id),
        ("POST", ["v1", "tasks", id, "pause"]) => task_write::pause(ctx, req, id),
        ("POST", ["v1", "tasks", id, "resume"]) => task_write::resume(ctx, req, id),
        ("POST", ["v1", "tasks", id, "command"]) => task_write::command(ctx, req, id),
        ("POST", ["v1", "sessions"]) => sessions::create(ctx, req),
        ("GET", ["v1", "sessions"]) => sessions::list(ctx, req),
        ("GET", ["v1", "sessions", id]) => sessions::get(ctx, id),
        ("DELETE", ["v1", "sessions", id]) => sessions::delete(ctx, id),
        ("POST", ["v1", "sessions", id, "messages"]) => {
            let body = json_body(req)?;
            chat::run_turn_json(ctx, id, &body)
        }
        ("POST", ["v1", "sessions", id, "cancel"]) => chat::cancel_turn(ctx, id),
        ("GET", ["v1", "agents"]) => agents::list(ctx, req),
        ("GET", ["v1", "agents", id]) => agents::get(ctx, id),
        ("POST", ["v1", "agents", id, "cancel"]) => agents::cancel(ctx, id),
        ("POST", ["v1", "agents", id, "pause"]) => agents::pause(ctx, id),
        ("POST", ["v1", "agents", id, "resume"]) => agents::resume(ctx, id),
        ("POST", ["v1", "sessions", id, "fork"]) => sessions::fork(ctx, id),
        ("POST", ["v1", "sessions", id, "rewind"]) => sessions::rewind(ctx, req, id),
        ("GET", ["v1", "memory", "search"]) => memory::search(ctx, req),
        ("POST", ["v1", "memory", "claims"]) => memory::add(ctx, req),
        ("GET", ["v1", "memory", "claims", id]) => memory::explain(ctx, id),
        ("GET", ["v1", "memory", "people"]) => memory::people(ctx),
        ("GET", ["v1", "memory", "people", email]) => memory::person(ctx, email),
        ("GET", ["v1", "approvals"]) => approvals::list(ctx, req),
        ("GET", ["v1", "approvals", id]) => approvals::show(ctx, id),
        ("POST", ["v1", "approvals", id, "approve"]) => approvals::approve(ctx, req, id),
        ("POST", ["v1", "approvals", id, "deny"]) => approvals::deny(ctx, req, id),
        ("GET", ["v1", "questions"]) => questions::list(ctx, req),
        ("POST", ["v1", "questions", id, "answer"]) => questions::answer(ctx, req, id),
        ("GET", ["v1", "jobs"]) => jobs::list(ctx),
        ("POST", ["v1", "jobs"]) => jobs::create(ctx, req),
        ("GET", ["v1", "jobs", id]) => jobs::get(ctx, id),
        ("PATCH", ["v1", "jobs", id]) => jobs::patch(ctx, req, id),
        ("DELETE", ["v1", "jobs", id]) => jobs::remove(ctx, id),
        ("POST", ["v1", "jobs", id, "run"]) => jobs::run_now(ctx, id),
        ("GET", ["v1", "jobs", id, "runs"]) => jobs::runs(ctx, req, id),
        ("POST", ["v1", "artifacts"]) => artifacts::artifact_create(ctx, req),
        // The literal "quota" arm must come before the `{id}` arm,
        // or "quota" would match as an artifact id.
        ("GET", ["v1", "artifacts", "quota"]) => artifacts::artifact_quota(ctx),
        ("GET", ["v1", "artifacts", id]) => artifacts::artifact_get(ctx, req, id),
        ("DELETE", ["v1", "artifacts", id]) => artifacts::artifact_delete(ctx, id),
        ("GET", ["v1", "artifacts", id, "shares"]) => artifacts::artifact_shares(ctx, id),
        ("POST", ["v1", "artifacts", id, "share"]) => artifacts::artifact_share(ctx, id),
        ("POST", ["v1", "artifacts", id, "revoke"]) => artifacts::artifact_revoke(ctx, id),
        ("GET", ["v1", "shared", token]) => artifacts::artifact_shared(ctx, token),
        ("GET", ["v1", "inference", "usage"]) => inference::usage(ctx, req),
        ("GET", ["v1", "skills"]) => resources::skills_list(ctx),
        ("GET", ["v1", "connectors"]) => resources::connectors_list(ctx),
        ("GET", ["v1", "connectors", name]) => resources::connector_status(ctx, name),
        ("GET", ["v1", "goals"]) => resources::goals_list(ctx, req),
        ("POST", ["v1", "goals"]) => resources::goals_create(ctx, req),
        ("GET", ["v1", "goals", id]) => resources::goal_get(ctx, id),
        ("GET", ["v1", "feed"]) => resources::feed_list(ctx, req),
        ("GET", ["v1", "ideas"]) => resources::ideas_list(ctx, req),
        _ => {
            if ROUTES.iter().any(|(_, p, _)| matches_shape(p, &segments)) {
                Err(ApiError::new(
                    405,
                    "method_not_allowed",
                    format!("{m} 不适用于 {}", req.path),
                ))
            } else {
                Err(ApiError::not_found("接口"))
            }
        }
    }
}

/// `GET /v1/status`: daemon state, model wiring, queue depths.
fn status(ctx: &ApiCtx) -> Result<(u16, Value), ApiError> {
    let db = &ctx.app.db;
    let meta = |k: &str| db.meta(k).ok().flatten().unwrap_or_default();
    let enabled_jobs = JobStore::new(db)
        .list()
        .map(|jobs| jobs.iter().filter(|j| j.enabled).count())
        .unwrap_or(0);
    let pending = ApprovalQueue::new(db)
        .list(Some(ApprovalStatus::Pending))
        .map(|a| a.len())
        .unwrap_or(0);
    Ok((
        200,
        json!({
            "daemon": meta("daemon_state"),
            "started_at": meta("daemon_started_at"),
            "last_tick": meta("daemon_last_tick"),
            "model_configured": !ctx.app.config.resolved_models().is_empty(),
            "enabled_jobs": enabled_jobs,
            "pending_approvals": pending,
        }),
    ))
}
