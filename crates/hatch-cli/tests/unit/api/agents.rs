use super::*;
use crate::app::App;
use hatch_agent::RegistryEntry;
use hatch_core::CancelToken;
use hatch_mcp::http_proto::parse_request;
use std::sync::Arc;

fn ctx() -> (tempfile::TempDir, Arc<ApiCtx>) {
    let dir = tempfile::tempdir().unwrap();
    let app = Arc::new(App::open(Some(dir.path())).unwrap());
    (dir, Arc::new(ApiCtx::new(app)))
}

fn seed(ctx: &ApiCtx, id: &str, status: RunStatus) {
    let store = RunStore::new(&ctx.app.db);
    let now = hatch_core::time::now();
    store
        .create(id, "session:s", "s", 1, "explore", "查预算", status, &now)
        .unwrap();
}

#[test]
fn list_get_and_cancel_flow() {
    let (_dir, ctx) = ctx();
    seed(&ctx, "sa_1", RunStatus::Running);
    seed(&ctx, "sa_2", RunStatus::Completed);
    let raw = b"GET /v1/agents?limit=10 HTTP/1.1\r\nHost: x\r\n\r\n";
    let req = parse_request(&mut std::io::Cursor::new(&raw[..])).unwrap();
    let (status, body) = list(&ctx, &req).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["agents"].as_array().unwrap().len(), 2);
    let (status, body) = get(&ctx, "sa_1").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["status"], "running");
    assert_eq!(body["events"].as_array().unwrap().len(), 0);
    assert!(body["handoff"].is_null());
    assert!(get(&ctx, "sa_nope").is_err(), "unknown run is 404");
}

#[test]
fn cancel_owned_running_then_finished_is_idempotent() {
    let (_dir, ctx) = ctx();
    seed(&ctx, "sa_1", RunStatus::Running);
    // A live child owned by this process: register a fake entry.
    let token = CancelToken::new();
    assert!(ctx.app.subagent_registry.register(
        "sa_1",
        RegistryEntry::new(token.clone(), "s".into(), "session:s".into()).0
    ));
    let (status, body) = cancel(&ctx, "sa_1").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["cancelled"], true);
    assert!(token.is_cancelled());
    // Already finished: cancelling again reports no-op, not an error.
    seed(&ctx, "sa_2", RunStatus::Completed);
    let (status, body) = cancel(&ctx, "sa_2").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["cancelled"], false);
    assert_eq!(body["status"], "completed");
    assert!(cancel(&ctx, "sa_nope").is_err(), "unknown run is 404");
}

#[test]
fn cancel_running_but_not_owned_is_409() {
    let (_dir, ctx) = ctx();
    seed(&ctx, "sa_1", RunStatus::Running);
    // No registry entry: another process owns it (or it is stale).
    let err = cancel(&ctx, "sa_1").unwrap_err();
    assert_eq!(err.status, 409);
    assert_eq!(err.code, "not_owned");
}

/// A live process the API can pause and resume. Killed on drop.
struct LiveSleeper {
    child: std::process::Child,
}

impl Drop for LiveSleeper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn pause_resume_flow_with_a_real_process() {
    let (_dir, ctx) = ctx();
    let mut sleeper = LiveSleeper {
        child: std::process::Command::new("sleep").arg("60").spawn().expect("sleep must exist for this test"),
    };
    let pid = sleeper.child.id();
    let store = RunStore::new(&ctx.app.db);
    let now = hatch_core::time::now();
    store.create("sa_1", "session:s", "s", 1, "explore", "查预算", RunStatus::Running, &now).unwrap();
    store.set_child_pid("sa_1", pid).unwrap();
    let token = CancelToken::new();
    assert!(ctx.app.subagent_registry.register(
        "sa_1",
        RegistryEntry::new(token.clone(), "s".into(), "session:s".into()).0
    ));
    let (status, body) = pause(&ctx, "sa_1").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["paused"], true);
    assert_eq!(body["status"], "paused");
    assert_eq!(store.get("sa_1").unwrap().unwrap().status, RunStatus::Paused);
    // A repeat pause is an idempotent no-op.
    let (status, body) = pause(&ctx, "sa_1").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["paused"], true);
    let (status, body) = resume(&ctx, "sa_1").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["resumed"], true);
    assert_eq!(body["status"], "running");
    assert_eq!(store.get("sa_1").unwrap().unwrap().status, RunStatus::Running);
    // A repeat resume is an idempotent no-op too.
    let (status, body) = resume(&ctx, "sa_1").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["resumed"], true);
    let _ = sleeper.child.kill();
    let _ = sleeper.child.wait();
}

#[test]
fn pause_resume_terminal_and_unowned() {
    let (_dir, ctx) = ctx();
    seed(&ctx, "sa_done", RunStatus::Completed);
    let (status, body) = pause(&ctx, "sa_done").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["paused"], false);
    assert_eq!(body["status"], "completed");
    let (status, body) = resume(&ctx, "sa_done").unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["resumed"], false);
    assert_eq!(body["status"], "completed");
    seed(&ctx, "sa_1", RunStatus::Running);
    let err = pause(&ctx, "sa_1").unwrap_err();
    assert_eq!(err.status, 409);
    assert_eq!(err.code, "not_owned");
    let err = resume(&ctx, "sa_1").unwrap_err();
    assert_eq!(err.status, 409);
    assert!(pause(&ctx, "sa_nope").is_err(), "unknown run is 404");
    assert!(resume(&ctx, "sa_nope").is_err(), "unknown run is 404");
}
