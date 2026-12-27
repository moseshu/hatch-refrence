//! Chat turns over the product API: `POST /v1/sessions/{id}/messages`.
//!
//! Two shapes, decided by `Accept`:
//!
//! * `Accept: text/event-stream` — the turn streams SSE events
//!   (`message` deltas, `tool_call` / `tool_result` progress,
//!   `approval_needed`, then `done` with the turn report). The turn
//!   runs on the connection thread. Progress streams immediately; candidate
//!   answer text is buffered until the independent completion guard finishes.
//! * Anything else — the turn runs to completion and the report comes
//!   back as one JSON body.
//!
//! A turn registers its [`CancelToken`] in `ctx.running` under the
//! session id, so `POST /v1/sessions/{id}/cancel` can stop it; the
//! token is removed when the turn ends either way. One turn at a time
//! per session — a second message while one runs gets 409.

use super::http::{write_error, SseWriter};
use super::{json_body, req_str, ApiCtx, ApiError};
use crate::commands::chat::{self, background, setup_from, TurnConfig, TurnSetup};
use crate::commands::chat_drain::drain_compaction;
use hatch_agent::{Agent, AgentConfig, ProgressKind, RunOptions, SessionStore, StopReason};
use hatch_agent::TurnReport;
use hatch_core::image::{validate_image, MAX_IMAGES};
use hatch_core::CancelToken;
use hatch_llm::{Router, StreamEvent};
use hatch_mcp::http_proto::HttpRequest;
use serde_json::{json, Value};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The turn report as API JSON.
pub fn report_json(r: &TurnReport) -> Value {
    let (stop, detail) = match &r.stop {
        StopReason::Answered => ("answered", None),
        StopReason::StepLimit => ("step_limit", None),
        StopReason::AwaitingApproval => ("awaiting_approval", None),
        StopReason::CallReserve => ("call_reserve", None),
        StopReason::Budget(m) => ("budget", Some(m.clone())),
        StopReason::Truncated(m) => ("truncated", Some(m.clone())),
        StopReason::ModelError(m) => ("model_error", Some(m.clone())),
        StopReason::Cancelled(m) => ("cancelled", Some(m.clone())),
        StopReason::VerificationBlocked(m) => ("verification_blocked", Some(m.clone())),
        StopReason::VerifiedFailure(m) => ("verified_failure", Some(m.clone())),
        StopReason::PlanDeviation(m) => ("plan_deviation", Some(m.clone())),
    };
    json!({
        "answer": r.answer,
        "verification": r.verification,
        "stop": stop,
        "stop_detail": detail,
        "steps": r.steps,
        "tool_calls": r.tool_calls,
        "approvals": r.approvals,
        "compacted": r.compacted,
        "compaction_requested": r.compaction_requested,
        "model_calls": r.model_calls,
        "usage": {
            "prompt_tokens": r.usage.prompt_tokens,
            "completion_tokens": r.usage.completion_tokens,
            "cached_tokens": r.usage.cached_tokens,
            "reasoning_tokens": r.usage.reasoning_tokens,
        },
        "tainted": r.tainted,
        "subagents": r.subagents,
    })
}

/// Optional `images` on a turn body: `[{"data": "<base64>",
/// "media_type": "image/png"}, …]`. Each image is validated (decodes,
/// size cap, magic bytes match the declared type) before the turn
/// starts; anything else is a 400, never a turn.
fn req_images(body: &Value) -> Result<Vec<(String, String)>, ApiError> {
    let Some(arr) = body.get("images") else {
        return Ok(Vec::new());
    };
    let arr = arr
        .as_array()
        .ok_or_else(|| ApiError::bad_field("images", "images 须为数组"))?;
    if arr.len() > MAX_IMAGES {
        return Err(ApiError::bad_field("images", format!(
            "一次最多 {MAX_IMAGES} 张图片，收到 {} 张",
            arr.len()
        )));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let data = item
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::bad_field(format!("images[{i}].data"), format!("images[{i}] 缺少 data")))?;
        let media_type = item
            .get("media_type")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::bad_field(format!("images[{i}].media_type"), format!("images[{i}] 缺少 media_type")))?;
        validate_image(data, media_type)
            .map_err(|e| ApiError::bad_field(format!("images[{i}]"), format!("images[{i}]: {e}")))?;
        out.push((data.to_string(), media_type.to_string()));
    }
    Ok(out)
}

/// What a turn needs from the configuration, or why no turn can begin.
/// The reason names no path; the log has the details.
pub(super) fn turn_config(ctx: &ApiCtx) -> Result<TurnConfig, ApiError> {
    chat::turn_config(&ctx.app, None).map_err(|e| {
        eprintln!("[api] 对话的配置无法使用：{e:#}");
        let why = match ctx.app.workspace(None) {
            Err(_) => "工作区目录无效",
            Ok(_) => "对话工具的配置无效",
        };
        ApiError::misconfigured(why)
    })
}

/// Shared pre-flight for both turn shapes: the session must exist, no
/// turn may be running for it, and the configuration must work. Returns
/// the router, the turn setup, background handoff lines and a fresh
/// cancel token (already registered in `ctx.running`).
fn prepare_turn(
    ctx: &ApiCtx,
    session: &str,
) -> Result<(Router, TurnSetup, Vec<String>, CancelToken), ApiError> {
    if !SessionStore::new(&ctx.app.db).exists(session)? {
        return Err(ApiError::not_found("会话"));
    }
    if ctx.running.lock().unwrap().contains_key(session) {
        return Err(ApiError::conflict("该会话已有进行中的回合"));
    }
    let router = (ctx.router_factory)()?;
    let setup = setup_from(&ctx.app, turn_config(ctx)?);
    let bg = background(&ctx.app)?;
    drain_compaction(&ctx.app, session);
    let cancel = CancelToken::new();
    {
        let mut running = ctx.running.lock().unwrap();
        if running.contains_key(session) {
            return Err(ApiError::conflict("该会话已有进行中的回合"));
        }
        running.insert(session.to_string(), cancel.clone());
    }
    Ok((router, setup, bg, cancel))
}

fn finish_turn(ctx: &ApiCtx, session: &str) {
    ctx.running.lock().unwrap().remove(session);
}

/// Build the [`Agent`] for an API turn. Approvals from API turns carry
/// origin `api:<session>` so they are attributable in the queue.
fn build_agent<'a>(
    ctx: &'a ApiCtx,
    router: &'a Router,
    setup: &'a TurnSetup,
    bg: Vec<String>,
    session: &str,
) -> Agent<'a> {
    Agent {
        db: &ctx.app.db,
        router,
        tools: &setup.tools,
        executors: &setup.executors,
        gate: &setup.gate,
        config: AgentConfig {
            user_name: ctx.app.config.user.name.clone(),
            user_email: ctx.app.user_email(),
            tz: ctx.app.tz,
            max_tokens: ctx.app.config.limits.max_tokens,
            max_steps: ctx.app.config.agent.max_steps,
            salience_half_life_days: ctx.app.config.agent.salience_half_life_days,
            total_budget: ctx.app.config.agent.total_budget,
            window_ratio: ctx.app.config.agent.window_ratio,
            context_window: router.context_window(hatch_llm::Workload::Main),
            delegation: setup.delegation.clone(),
            background: bg,
            skills: setup.skill_bodies.clone(),
            skill_tools: setup.skill_tools.clone(),
            origin: Some(format!("api:{session}")),
            completeness_check: ctx.app.config.agent.completeness_check,
            todo_tools: ctx.app.config.agent.todo_tools,
            intent_gate: hatch_tools::IntentGateMode::configured().unwrap_or_default(),
            ..Default::default()
        },
    }
}

/// Non-streaming turn: run to completion, return the report as JSON.
pub fn run_turn_json(
    ctx: &ApiCtx,
    session: &str,
    body: &Value,
) -> Result<(u16, Value), ApiError> {
    let text = req_str(body, "text")?;
    let images = req_images(body)?;
    let (router, setup, bg, cancel) = prepare_turn(ctx, session)?;
    let agent = build_agent(ctx, &router, &setup, bg, session);
    let now = hatch_core::time::now();
    let result = agent.run(
        session,
        &text,
        &now,
        RunOptions {
            on_delta: None,
            cancel: cancel.clone(),
            observer: None,
            on_step_event: None,
            images,
        },
    );
    finish_turn(ctx, session);
    if let Err(e) = ctx.app.record_usage(&router, &now) {
        eprintln!("[api] 记录用量失败：{e:#}");
    }
    match result {
        Ok(report) => {
            // P1 (piece 4): a subagent this turn delegated may be
            // bound to a ledger subtask — reconcile its result.
            crate::commands::task_delegate_reconcile::reconcile_turn_subagents(
                &ctx.app.db,
                &report.subagents,
                &now,
            );
            Ok((200, report_json(&report)))
        }
        Err(e) => Err(ApiError::internal(format!("回合失败：{e}"))),
    }
}

/// Cancel a running turn for `session`. 200 with `cancelled: false`
/// when no turn is running; the session itself must exist.
pub fn cancel_turn(ctx: &ApiCtx, session: &str) -> Result<(u16, Value), ApiError> {
    if !SessionStore::new(&ctx.app.db).exists(session)? {
        return Err(ApiError::not_found("会话"));
    }
    let cancelled = ctx
        .running
        .lock()
        .unwrap()
        .get(session)
        .map(|t| {
            t.cancel("api cancel");
            true
        })
        .unwrap_or(false);
    Ok((200, json!({"session": session, "cancelled": cancelled})))
}

/// SSE chat turn. Owns `stream` for the whole turn; returns the HTTP
/// status for the server log line. Pre-flight failures (bad body,
/// unknown session, turn already running, no model) are plain JSON
/// errors because the SSE stream has not started yet; once it has,
/// turn-level failures arrive as an SSE `error` event.
pub fn handle_message_stream(
    ctx: &ApiCtx,
    stream: &mut TcpStream,
    req: &HttpRequest,
    session: &str,
    request_id: &str,
) -> u16 {
    let body = match json_body(req) {
        Ok(b) => b,
        Err(e) => return write_error(stream, &e, request_id),
    };
    let text = match req_str(&body, "text") {
        Ok(t) => t,
        Err(e) => return write_error(stream, &e, request_id),
    };
    let images = match req_images(&body) {
        Ok(i) => i,
        Err(e) => return write_error(stream, &e, request_id),
    };
    let (router, setup, bg, cancel) = match prepare_turn(ctx, session) {
        Ok(t) => t,
        Err(e) => return write_error(stream, &e, request_id),
    };
    let writer = match SseWriter::start(stream, request_id) {
        Ok(w) => w,
        Err(_) => {
            finish_turn(ctx, session);
            return 200; // client is gone
        }
    };
    let _ = writer.comment("connected");
    let stop = Arc::new(AtomicBool::new(false));
    let heartbeat = writer.heartbeat(stop.clone());
    let w1 = writer.clone();
    let mut sink = move |e: StreamEvent| match e {
        StreamEvent::TextDelta(t) => {
            let _ = w1.event("message", &json!({"delta": t}).to_string());
        }
        // Tool calls arrive via the observer (with arguments); the
        // sink's start notification would only duplicate them.
        StreamEvent::ToolCallStarted { .. } | StreamEvent::Done => {}
    };
    let w2 = writer.clone();
    let observer = move |p: &hatch_agent::Progress| match p.kind {
        ProgressKind::ToolCall => {
            let _ = w2.event("tool_call", &json!({"detail": p.detail}).to_string());
        }
        ProgressKind::ToolResult => {
            let _ = w2.event("tool_result", &json!({"detail": p.detail}).to_string());
        }
        ProgressKind::Delegate => {
            let _ = w2.event(
                "tool_call",
                &json!({"detail": p.detail, "kind": "delegate"}).to_string(),
            );
        }
        ProgressKind::SubagentDone => {
            let _ = w2.event(
                "tool_result",
                &json!({"detail": p.detail, "kind": "subagent_done"}).to_string(),
            );
        }
        ProgressKind::Todo => {
            let _ = w2.event("todo", &json!({"detail": p.detail}).to_string());
        }
        _ => {}
    };
    let agent = build_agent(ctx, &router, &setup, bg, session);
    let now = hatch_core::time::now();
    let result = agent.run(
        session,
        &text,
        &now,
        RunOptions {
            on_delta: Some(&mut sink),
            cancel: cancel.clone(),
            observer: Some(&observer),
            on_step_event: None,
            images,
        },
    );
    finish_turn(ctx, session);
    stop.store(true, Ordering::SeqCst);
    let _ = heartbeat.join();
    if let Err(e) = ctx.app.record_usage(&router, &now) {
        eprintln!("[api] 记录用量失败：{e:#}");
    }
    match result {
        Ok(report) => {
            // P1 (piece 4): a subagent this turn delegated may be
            // bound to a ledger subtask — reconcile its result.
            crate::commands::task_delegate_reconcile::reconcile_turn_subagents(
                &ctx.app.db,
                &report.subagents,
                &now,
            );
            if !report.approvals.is_empty() {
                let _ = writer.event(
                    "approval_needed",
                    &json!({"approval_ids": report.approvals}).to_string(),
                );
            }
            let _ = writer.event("done", &report_json(&report).to_string());
            200
        }
        Err(e) => {
            // The status line already said 200; only the frame can fail.
            let e = ApiError::new(200, "turn_failed", e.to_string());
            let _ = writer.event("error", &e.to_json(request_id).to_string());
            200
        }
    }
}

