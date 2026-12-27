//! `GET /v1/capabilities` and `GET /v1/ready` ([`super::system`]).

use super::contract_spec::Contract;
use super::system::{capabilities, ready, Probe, PROBE_RETRY};
use super::{ApiCtx, ApiError};
use crate::app::App;
use crate::commands::task_plan_runner::server_tools;
use crate::commands::task_react_turn::react_tools;
use hatch_artifacts::store::{ArtifactKind, ArtifactStore};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::Router;
use hatch_tools::builtin::default_registry;
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn ctx(change: impl FnOnce(&mut App)) -> (tempfile::TempDir, ApiCtx) {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::open(Some(dir.path())).unwrap();
    change(&mut app);
    (dir, ApiCtx::new(Arc::new(app)))
}

fn entry(ctx: &ApiCtx, may_write: bool, id: &str) -> Value {
    entry_of(ctx, "capabilities", may_write, id)
}

fn entry_of(ctx: &ApiCtx, list: &str, may_write: bool, id: &str) -> Value {
    let (status, body) = capabilities(ctx, may_write).unwrap();
    Contract::load().check_reply("GET", "/v1/capabilities", status, &body);
    let list = body[list].as_array().unwrap();
    list.iter().find(|c| c["id"] == id).unwrap_or_else(|| panic!("no {id}")).clone()
}

fn state(ctx: &ApiCtx, id: &str) -> String {
    state_of(ctx, "capabilities", id)
}

fn state_of(ctx: &ApiCtx, list: &str, id: &str) -> String {
    let entry = entry_of(ctx, list, true, id);
    // Every state but the good one says why.
    assert_eq!(entry["state"] == "available", entry["detail"] == "", "{entry}");
    entry["state"].as_str().unwrap().to_string()
}

#[test]
fn a_missing_model_a_broken_one_and_a_working_one_are_told_apart() {
    let (_dir, mut ctx) = ctx(|_| ());
    assert_eq!(state(&ctx, "chat"), "not_configured");
    ctx.router_factory = Arc::new(|| Err(ApiError::misconfigured("未知模型 fast")));
    assert_eq!(state(&ctx, "chat"), "unavailable");
    ctx.router_factory = Arc::new(|| Ok(Router::single(Arc::new(ScriptedModel::ok("test", vec![])))));
    assert_eq!(state(&ctx, "chat"), "available");
    // Tasks need a worker besides, and are as good as the model then.
    assert_eq!(state(&ctx, "background_tasks"), "unavailable");
    let _worker = ctx.app.task_waker.attend();
    assert_eq!(state(&ctx, "background_tasks"), "available");
}

#[test]
fn what_a_token_may_do_is_reported_apart_from_what_the_server_can() {
    let (_dir, ctx) = ctx(|app| app.config.web.fetch = true);
    for may_write in [false, true] {
        let fetch = entry(&ctx, may_write, "web_fetch");
        assert_eq!(fetch["state"], "available");
        assert_eq!(fetch["authorized"], may_write);
    }
}

#[test]
fn what_is_switched_off_is_not_configured() {
    let (_dir, ctx) = ctx(|app| {
        app.config.web.fetch = false;
        app.config.browser.enabled = false;
    });
    for id in ["web_fetch", "web_search", "browser", "workspace_files", "run_commands", "mcp"] {
        assert_eq!(state(&ctx, id), "not_configured", "{id}");
    }
}

/// What a task is said to have is what its registries hold, whatever is
/// configured for the chat.
#[test]
fn the_tools_of_a_task_are_reported_apart_from_those_of_a_chat() {
    let (_dir, ctx) = ctx(|app| {
        app.config.web.fetch = false;
        app.config.web.search_url = "http://127.0.0.1:9".into();
        app.config.browser.enabled = false;
    });
    let task = |id: &str| state_of(&ctx, "task_capabilities", id);
    assert_eq!(state(&ctx, "web_fetch"), "not_configured");
    assert_eq!(state(&ctx, "web_search"), "available");
    assert_eq!(task("browser"), state(&ctx, "browser"));
    for id in ["workspace_files", "mcp"] {
        assert_eq!(task(id), "not_supported", "{id}");
    }
    let registries = [react_tools(default_registry(), None), server_tools()];
    for (id, tool) in [("web_fetch", "web_fetch"), ("web_search", "web_search"), ("run_commands", "shell_run")] {
        let offered = registries.iter().any(|r| r.get(tool).is_some());
        assert_eq!(task(id) != "not_supported", offered, "{id}");
    }
    assert_eq!(task("web_fetch"), "available");
    assert_eq!(entry_of(&ctx, "task_capabilities", false, "web_fetch")["authorized"], false);
}

#[test]
fn a_failed_probe_is_tried_again_and_a_good_one_is_kept() {
    let probe = Probe::default();
    let start = Instant::now();
    assert!(!probe.works(start, || false));
    let soon = start + PROBE_RETRY - Duration::from_secs(1);
    assert!(!probe.works(soon, || panic!("asked again too soon")));
    assert!(probe.works(start + PROBE_RETRY, || true));
    let much_later = start + PROBE_RETRY * 100;
    assert!(probe.works(much_later, || panic!("a success is kept")));
}

#[test]
fn a_used_up_quota_is_neither_missing_nor_broken() {
    let (_dir, ctx) = ctx(|app| app.config.artifacts.max_artifacts = Some(1));
    assert_eq!(state(&ctx, "artifacts"), "available");
    ArtifactStore::new(&ctx.app.artifacts_dir())
        .build(None, "报告", ArtifactKind::parse("document").unwrap(), "正文", "test")
        .unwrap();
    assert_eq!(state(&ctx, "artifacts"), "quota_limited");
}

#[test]
fn ready_needs_the_scheduler_and_a_live_worker() {
    let (_dir, ctx) = ctx(|_| ());
    let ask = || {
        let (status, body) = ready(&ctx).unwrap();
        Contract::load().check_reply("GET", "/v1/ready", status, &body);
        assert_eq!(body["ready"], status == 200);
        status
    };
    assert_eq!(ask(), 503);
    let worker = ctx.app.task_waker.attend();
    // What a crashed run left behind is not this process running.
    ctx.app.db.set_meta("daemon_state", "running").unwrap();
    assert_eq!(ask(), 503, "no scheduler");
    ctx.app.scheduler_running.store(true, Ordering::SeqCst);
    // No model is configured here, and that alone does not make it unready.
    assert_eq!(ask(), 200);
    drop(worker);
    assert_eq!(ask(), 503, "the worker is gone");
    let _worker = ctx.app.task_waker.attend();
    ctx.app.scheduler_running.store(false, Ordering::SeqCst);
    assert_eq!(ask(), 503, "the scheduler is gone");
}
