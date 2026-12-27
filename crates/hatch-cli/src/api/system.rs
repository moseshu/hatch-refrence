//! What this server can do and whether it is ready to work:
//! `GET /v1/capabilities` and `GET /v1/ready`. Both need a credential;
//! `/v1/health` stays the public probe that only says the process lives.
//!
//! Neither contacts anything outside this machine. "Available" means
//! configured and passing the checks possible here, not that a model
//! provider or an MCP server would answer.

use super::{ApiCtx, ApiError};
use hatch_artifacts::quota::usage;
use hatch_sandbox::SandboxMode;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a failed probe is believed before it is tried again.
pub(super) const PROBE_RETRY: Duration = Duration::from_secs(30);

/// The last answer of a check too costly for every request. A success
/// holds while the server runs. A failure may have been a passing one (a
/// full disk, a timeout), so it holds for [`PROBE_RETRY`] only.
#[derive(Default)]
pub struct Probe(Mutex<Option<(bool, Instant)>>);

impl Probe {
    /// Requests that come while a check runs wait for its answer.
    pub(super) fn works(&self, now: Instant, check: impl FnOnce() -> bool) -> bool {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match *last {
            Some((true, _)) => true,
            Some((false, at)) if now.saturating_duration_since(at) < PROBE_RETRY => false,
            _ => {
                let ok = check();
                *last = Some((ok, now));
                ok
            }
        }
    }
}

/// Whether the server could do something, whoever asks.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Found {
    Available,
    /// Off or not set up: the owner has to configure it.
    NotConfigured(&'static str),
    /// Set up, but it does not work now.
    Unavailable(String),
    /// Not built for this: no configuration changes it.
    NotSupported(&'static str),
    /// Works, but a limit is used up.
    QuotaLimited(&'static str),
}

impl Found {
    fn parts(&self) -> (&'static str, &str) {
        match self {
            Found::Available => ("available", ""),
            Found::NotConfigured(why) => ("not_configured", why),
            Found::Unavailable(why) => ("unavailable", why),
            Found::NotSupported(why) => ("not_supported", why),
            Found::QuotaLimited(why) => ("quota_limited", why),
        }
    }
}

/// `GET /v1/capabilities`. `state` is about the server and `authorized`
/// about the credential that asks, so a client can tell "ask the owner to
/// set it up" from "this token may not". `capabilities` is about the server
/// and a chat turn, `task_capabilities` about the tools of a background
/// task, which gets its own set.
pub fn capabilities(ctx: &ApiCtx, may_write: bool) -> Result<(u16, Value), ApiError> {
    let model = model(ctx);
    // All but reading take a write endpoint to use: a tool is only ever
    // called by a turn or a task.
    let server = [
        ("chat", chat(ctx, &model)),
        ("background_tasks", background_tasks(ctx, model)?),
        ("decide_approvals", Found::Available),
        ("artifacts", artifacts(ctx)?),
        ("workspace_files", workspace(ctx)),
        ("run_commands", commands(ctx)),
        ("web_fetch", web_fetch(ctx)),
        ("web_search", web_search(ctx)),
        ("browser", browser(ctx)),
        ("mcp", mcp(ctx)),
    ];
    let list = |found: &[(&str, Found)]| -> Vec<Value> {
        found
            .iter()
            .map(|(id, found)| {
                let (state, detail) = found.parts();
                json!({"id": id, "state": state, "authorized": may_write, "detail": detail})
            })
            .collect()
    };
    let body = json!({"capabilities": list(&server), "task_capabilities": list(&task_tools(ctx))});
    Ok((200, body))
}

/// What the tools of a background task can do: `react_tools` for one done
/// in a single turn, `plan_tools` for one with a plan. Neither looks at
/// `[web] fetch` or `[workspace]`.
fn task_tools(ctx: &ApiCtx) -> [(&'static str, Found); 6] {
    [
        ("workspace_files", Found::NotSupported("后台任务不能使用工作区，只能读写自己的结果目录")),
        // Plan steps only, in the directory of the task's results.
        ("run_commands", sandbox(ctx)),
        ("web_fetch", Found::Available),
        ("web_search", Found::NotSupported("后台任务没有搜索工具")),
        ("browser", browser(ctx)),
        ("mcp", Found::NotSupported("后台任务不能调用 MCP 工具")),
    ]
}

/// The same checks a chat turn makes before it starts.
fn chat(ctx: &ApiCtx, model: &Found) -> Found {
    if *model != Found::Available {
        return model.clone();
    }
    match super::chat::turn_config(ctx) {
        Ok(_) => Found::Available,
        Err(e) => Found::Unavailable(e.message),
    }
}

fn model(ctx: &ApiCtx) -> Found {
    match (ctx.router_factory)() {
        Ok(_) => Found::Available,
        Err(e) if e.code == "model_not_configured" => Found::NotConfigured("没有配置模型"),
        Err(e) => Found::Unavailable(e.message),
    }
}

fn background_tasks(ctx: &ApiCtx, model: Found) -> Result<Found, ApiError> {
    let open = hatch_release::FlagStore::new(&ctx.app.db).is_enabled(hatch_release::NEW_TASK_ENTRY)?;
    Ok(if !open {
        Found::Unavailable("新任务入口已关闭".into())
    } else if !ctx.app.task_waker.is_attended() {
        Found::Unavailable("后台任务执行器没有运行".into())
    } else {
        model
    })
}

fn artifacts(ctx: &ApiCtx) -> Result<Found, ApiError> {
    let quota = ctx.app.config.artifact_quota();
    let used = usage(&ctx.app.artifacts_dir())?;
    // A new version of an existing artifact may still fit.
    Ok(if quota.max_artifacts > 0 && used.count >= quota.max_artifacts {
        Found::QuotaLimited("产物数量已达上限，不能新建")
    } else if quota.max_total_bytes > 0 && used.total_bytes >= quota.max_total_bytes {
        Found::QuotaLimited("产物总大小已达上限")
    } else {
        Found::Available
    })
}

// The reasons below name no path: a client has no use for one.

fn workspace(ctx: &ApiCtx) -> Found {
    match ctx.app.workspace(None) {
        Ok(Some(_)) => Found::Available,
        Ok(None) => Found::NotConfigured("没有配置工作区目录"),
        Err(_) => Found::Unavailable("工作区目录无效".into()),
    }
}

fn commands(ctx: &ApiCtx) -> Found {
    let files = workspace(ctx);
    if files != Found::Available {
        return files;
    }
    sandbox(ctx)
}

fn sandbox(ctx: &ApiCtx) -> Found {
    let works = ctx.command_probe.works(Instant::now(), || match ctx.app.sandbox() {
        Ok(sandbox) => sandbox.mode == SandboxMode::None || sandbox.probe().is_ok(),
        Err(_) => false,
    });
    if works {
        Found::Available
    } else {
        Found::Unavailable("命令沙箱在这台机器上不可用".into())
    }
}

fn web_fetch(ctx: &ApiCtx) -> Found {
    if ctx.app.config.web.fetch {
        Found::Available
    } else {
        Found::NotConfigured("没有开启网页读取")
    }
}

fn web_search(ctx: &ApiCtx) -> Found {
    if ctx.app.config.web.search_url.is_empty() {
        Found::NotConfigured("没有配置搜索服务")
    } else {
        Found::Available
    }
}

fn browser(ctx: &ApiCtx) -> Found {
    if !ctx.app.config.browser.enabled {
        return Found::NotConfigured("没有开启浏览器工具");
    }
    match hatch_browser::find_chromium(ctx.app.browser_config().chromium_path.as_deref()) {
        Some(_) => Found::Available,
        None => Found::Unavailable("找不到 Chromium 或 Chrome".into()),
    }
}

fn mcp(ctx: &ApiCtx) -> Found {
    if ctx.app.config.mcp_servers.iter().any(|s| s.enabled) {
        Found::Available
    } else {
        Found::NotConfigured("没有启用 MCP 连接器")
    }
}

/// `GET /v1/ready`: 200 when the server can take work and carry it out,
/// 503 otherwise, with the same body. A missing model is not a reason:
/// what is stored stays readable, and `/v1/capabilities` reports it.
pub fn ready(ctx: &ApiCtx) -> Result<(u16, Value), ApiError> {
    let checks = [
        ("database", ctx.app.db.meta("daemon_state").is_ok()),
        // Not the state in the database: a crash leaves it at `running`.
        ("scheduler", ctx.app.scheduler_running.load(Ordering::SeqCst)),
        ("task_worker", ctx.app.task_waker.is_attended()),
    ];
    let ready = checks.iter().all(|(_, ok)| *ok);
    let list: Vec<Value> = checks.iter().map(|(name, ok)| json!({"name": name, "ok": ok})).collect();
    Ok((if ready { 200 } else { 503 }, json!({"ready": ready, "checks": list})))
}
