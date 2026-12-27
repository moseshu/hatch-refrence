//! Task write endpoints (P0 product closed loop): create and the
//! control plane for external clients — `POST /v1/tasks`,
//! `POST /v1/tasks/{id}/pause`, `/resume`, `/command`.
//!
//! The read endpoints live in [`super::tasks`]; the write side is
//! split out so neither file grows past the 400-line rule.

use super::{json_body, opt_str, req_str, ApiCtx, ApiError};
use crate::commands::task_command_edit::{apply_command_edit, CommandEdit};
use crate::commands::task_control::{
    pause_task, resume_task_with_budget, resume_task_with_driver,
};
use crate::commands::task_driver::Driver;
use crate::commands::task_run_params::RunParams;
use hatch_core::time::now;
use hatch_mcp::http_proto::HttpRequest;
use hatch_tasks::{CreateOutcome, TaskStore};
use serde_json::{json, Value};

/// `POST /v1/tasks` — create a task on the durable ledger and hand
/// it to the resident worker. The task, its mail source and budget, and
/// its execution parameters (`task_run_params`) are written in one
/// transaction. Submitting the same thing again only finds the task:
/// what the user changed since (a raised budget, another source)
/// stays. This is a new-task entry: the task-9 flag closes it exactly
/// like `task create`.
pub fn create(ctx: &ApiCtx, req: &HttpRequest) -> Result<(u16, Value), ApiError> {
    hatch_release::ensure_new_task_entry(&ctx.app.db).map_err(ApiError::from)?;
    let body = json_body(req)?;
    let params = RunParams::from_create_body(&body).map_err(ApiError::from)?;
    let key = opt_str(&body, "idempotency_key");
    let hash = params.payload_hash().map_err(ApiError::from)?;
    let params_json = params.to_canonical_json().map_err(ApiError::from)?;
    let store = TaskStore::new(&ctx.app.db);
    let outcome = ctx
        .app
        .db
        .transaction(|_| {
            let created = store.create_with_params(
                &params.kind,
                &params.title,
                "api",
                "",
                3,
                key.as_deref(),
                &hash,
                &params_json,
                &now(),
            )?;
            let CreateOutcome::Created(task) = &created else {
                return params.settle_conflict(&ctx.app.db, created);
            };
            // The approval executor and the budget check read these from
            // the task row, not from the params JSON.
            store.set_source(&task.id, &params.source, &now())?;
            if params.max_model_calls > 0 {
                store.set_budget(&task.id, params.max_model_calls, &now())?;
            }
            Ok(created)
        })
        .map_err(ApiError::from)?;
    let (task, duplicate) = match outcome {
        CreateOutcome::Created(t) => (t, false),
        CreateOutcome::Duplicate(t) => (t, true),
        CreateOutcome::Conflict { existing_id } => {
            return Err(ApiError::conflict(format!(
                "idempotency_key 已用于其他内容的任务 {existing_id}（同一键只能提交相同内容）"
            )));
        }
    };
    // The task is queued; the resident worker sweeps within seconds,
    // and this wake skips the wait entirely.
    crate::commands::task_resident::wake(&ctx.app);
    Ok((
        202,
        json!({
            "id": task.id,
            "status": task.status.as_str(),
            "kind": task.kind,
            "title": task.title,
            "duplicate": duplicate,
        }),
    ))
}

/// `POST /v1/tasks/{id}/pause` — body `{"note"?}`. Pauses the task
/// at the next step boundary, exactly like `hatch task pause`.
pub fn pause(ctx: &ApiCtx, req: &HttpRequest, id: &str) -> Result<(u16, Value), ApiError> {
    let body = json_body(req)?;
    let note = opt_str(&body, "note").unwrap_or_default();
    let msg = pause_task(&ctx.app.db, id, &note, &now())?;
    Ok((200, json!({ "message": msg })))
}

/// `POST /v1/tasks/{id}/resume` — body `{"note"?, "driver"?,
/// "max_model_calls"?}`.
/// Resumes a paused task to queued and wakes the resident worker,
/// which claims it from the breakpoint — no manual `task run`. A task
/// blocked on `confirm` needs `driver` (T02): how to run it is the
/// user's decision, never a default. A task that spent its model-call
/// budget needs a larger `max_model_calls`.
pub fn resume(ctx: &ApiCtx, req: &HttpRequest, id: &str) -> Result<(u16, Value), ApiError> {
    let body = json_body(req)?;
    let note = opt_str(&body, "note").unwrap_or_default();
    let driver = match body.get("driver") {
        None | Some(Value::Null) => None,
        Some(v) => Some(Driver::parse(v.as_str().unwrap_or_default())?),
    };
    let msg = match (body.get("max_model_calls"), driver) {
        (None | Some(Value::Null), driver) => {
            resume_task_with_driver(&ctx.app.db, id, &note, driver, &now())?
        }
        (Some(v), None) => {
            let max = v
                .as_u64()
                .ok_or_else(|| hatch_core::Error::Invalid("max_model_calls 须为非负整数".into()))?;
            resume_task_with_budget(&ctx.app.db, id, &note, max, &now())?
        }
        (Some(_), Some(_)) => {
            return Err(hatch_core::Error::Invalid(
                "driver 与 max_model_calls 不能同时用".into(),
            )
            .into())
        }
    };
    crate::commands::task_resident::wake(&ctx.app);
    Ok((200, json!({ "message": msg })))
}

/// `POST /v1/tasks/{id}/command` — body `{"expected_version",
/// "summary", "edit"?}`. A mid-task instruction (§10.2): the version
/// the client saw must still be current, or the command is refused
/// as stale. A successful command bumps the plan version and
/// invalidates older approvals. P1: an optional structured `edit`
/// object (`{"step", ...}`), or a `把X改成Y` replacement in the
/// summary, is resolved to a validated step edit among unexecuted
/// steps only — an ambiguous target blocks with a reason instead of
/// guessing. Without an edit, the text is recorded only.
pub fn command(ctx: &ApiCtx, req: &HttpRequest, id: &str) -> Result<(u16, Value), ApiError> {
    let body = json_body(req)?;
    let expected_version = body
        .get("expected_version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| ApiError::bad_field("expected_version", "缺少字段 expected_version（数字）"))?;
    let summary = req_str(&body, "summary")?;
    if summary.trim().is_empty() {
        return Err(ApiError::bad_field("summary", "summary 不能为空"));
    }
    let edit = match body.get("edit") {
        Some(v) if !v.is_null() => Some(
            CommandEdit::from_json(v)
                .map_err(|e| ApiError::bad_field("edit", e.to_string()))?,
        ),
        _ => None,
    };
    let msg = apply_command_edit(&ctx.app.db, id, expected_version, &summary, edit.as_ref(), "api", &now())?;
    Ok((200, json!({ "message": msg })))
}
