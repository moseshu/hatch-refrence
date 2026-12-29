//! `hatch mcp` — list, test and call configured MCP servers (stdio and
//! HTTP), and serve hatch's own tools as an MCP server over stdio
//! (`hatch mcp serve`) or streamable HTTP
//! (`hatch mcp serve --transport http`).
//!
//! Servers come from `[[mcp_servers]]` in config.toml. Every entry point
//! here first syncs the persisted trust records with the configuration on
//! disk (removed, disabled and re-launched servers are withdrawn even if
//! the command then stops early; a configuration that cannot be read or
//! validated stops the command and changes nothing), then goes through the
//! same trust store as the assistant. What a listing returns is recorded or
//! acted on only if the configuration still declares the server the same
//! way once it arrives, and `call` checks that again right before the call.
//! `list` and
//! `test` reconcile what the server lists and show each tool's trust state,
//! and `call` refuses a tool that is not trusted at its current definition
//! (new, changed, re-added or from a changed server) — `--approve` does not
//! skip review. A trusted read-only tool then runs directly; one that may
//! change state requires `--approve`, and the confirmation is printed
//! explicitly.
//!
//! The server (`serve`) exposes the built-in, file/shell/web, artifact
//! and connector tools through the same gatekeeper/approval path as a chat
//! turn. A call that needs approval is NOT executed: the reply carries
//! `structuredContent.status == "approval_required"` plus the approval
//! id, and the caller polls the `approval_status` tool. HTTP transport
//! additionally needs a bearer token off loopback (per-client tokens
//! from `hatch mcp token create`, or the legacy shared token in vault
//! `mcp-http` / `HATCH_MCP_TOKEN`); see `docs/SECURITY.md` §9d. MCP client tools
//! (`mcp_*`) and skill-management tools are deliberately not exposed.

use super::mcp_auth::{check_http_bind, resolve_serve_token};
use super::mcp_token::McpTokenCmd;
use crate::app::App;
use anyhow::{anyhow, bail, Result};
use clap::Subcommand;
use hatch_mcp::{
    registry_path, AnyClient, ClientRegistry, HttpServer, HttpServerConfig,
    McpServerConfig, OAuthSession, Server,
};
use hatch_tools::builtin::browser::add_browser_tools;
use hatch_tools::builtin::add_general_tools;
use serde_json::Value;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Subcommand)]
pub enum McpCmd {
    /// 列出配置的 MCP 服务器（启用的会尝试连接并显示工具数）
    List,
    /// 按客户端 token 管理（HTTP 服务端的鉴权）：每个客户端一个命名
    /// token，带作用域，可单独撤销、立即生效。token 明文只在创建时
    /// 显示一次，注册表（<home>/mcp-clients.json，0600）里只存哈希。
    Token {
        #[command(subcommand)]
        cmd: McpTokenCmd,
    },
    /// 连接一个服务器：ping + 列出工具/资源/提示词
    Test { server: String },
    /// 列出停用待复核的 MCP 工具（新接入、定义变化、删除后重现、服务器
    /// 配置变化），并显示确认过的版本与当前版本的差异
    Review {
        /// 只看某个服务器
        server: Option<String>,
    },
    /// 复核后重新启用一个 MCP 工具：必须给出你复核时看到的版本（`review`
    /// 输出的 12 位短摘要或完整摘要）；之后版本又变了会被拒绝
    Trust {
        server: String,
        tool: String,
        /// 复核时看到的版本
        version: String,
    },
    /// 登录一个需要 OAuth 的远程 MCP 服务器（PKCE + loopback 回调）：
    /// 打印授权地址，在浏览器打开登录，回调后 token 存进
    /// `<home>/mcp-oauth/<server>/tokens.json`（0600）。登录一次后
    /// `test`/`call` 与对话里的工具调用会自动刷新 token。
    Login { server: String },
    /// 调用一个服务器的工具（配置里 read_only_tools 声明的只读工具直接执行，
    /// 其余都需要 --approve）
    Call {
        server: String,
        tool: String,
        /// JSON 参数对象，如 '{"query": "x"}'
        args: String,
        /// 确认执行没有声明为只读的调用（会在输出里明确写出确认）
        #[arg(long)]
        approve: bool,
    },
    /// 以 MCP 服务器模式运行：把 hatch 的工具通过 stdio 或 streamable
    /// HTTP 暴露给 MCP 客户端（`hatch mcp server` 是同义词）。每个工具
    /// 调用走审批/门禁；需要审批的调用不执行，返回 approval_required +
    /// 审批 id，调用方用 approval_status 工具轮询。stdio 时 stdout 是
    /// 协议本身，日志只写 stderr；HTTP 时默认只监听 127.0.0.1:8080。
    #[command(alias = "server")]
    Serve {
        /// 每个工具调用的超时秒数（默认 60）
        #[arg(long, default_value_t = 60)]
        timeout_secs: u64,
        /// 传输方式：stdio（默认）或 http（streamable HTTP，协议 2025-03-26）
        #[arg(long, default_value = "stdio")]
        transport: String,
        /// HTTP 传输的监听地址（默认 127.0.0.1:8080；stdio 时忽略）
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: String,
        /// 强制 stdio 传输；接受该标志以便与 `hatch mcp server --stdio` 兼容
        #[arg(long)]
        stdio: bool,
        /// TLS 证书（PEM 链），与 --tls-key 成对出现；HTTP 传输时在
        /// 进程内终止 TLS。非回环绑定默认要求 TLS + token。
        #[arg(long)]
        tls_cert: Option<String>,
        /// TLS 私钥（PEM），与 --tls-cert 成对出现
        #[arg(long)]
        tls_key: Option<String>,
        /// 明确允许非回环绑定不用 TLS（明文 HTTP；启动时打印警告）
        #[arg(long)]
        allow_plain_http: bool,
    },
}

fn find_server(servers: &[McpServerConfig], name: &str) -> Result<McpServerConfig> {
    let cfg = servers
        .iter()
        .find(|s| s.name == name)
        .cloned()
        .ok_or_else(|| anyhow!("没有配置 MCP 服务器 `{name}`（见 config.toml 的 [[mcp_servers]]）"))?;
    if !hatch_mcp::valid_server_name(&cfg.name) {
        bail!("MCP 服务器名 {name:?} 不合法：只能用 1–64 个字母、数字、_ 或 -");
    }
    Ok(cfg)
}

/// A server `test` or `call` may use: configured, validly named and
/// enabled. A disabled server is off for every entry point, the assistant's
/// and the CLI's alike; enable it in config.toml to use it again (its tools
/// then need review).
fn enabled_server(servers: &[McpServerConfig], name: &str) -> Result<McpServerConfig> {
    let cfg = find_server(servers, name)?;
    if !cfg.enabled {
        bail!("MCP 服务器 {name} 已停用（config.toml 中 enabled = false），未连接也未调用");
    }
    Ok(cfg)
}

pub(crate) fn connect(app: &App, cfg: &McpServerConfig) -> Result<AnyClient> {
    let mut env_map: HashMap<String, String> = HashMap::new();
    for name in &cfg.env {
        match std::env::var(name) {
            Ok(v) if !v.is_empty() => {
                env_map.insert(name.clone(), v);
            }
            _ => bail!("MCP 服务器 {}：环境变量 {name} 未设置", cfg.name),
        }
    }
    // HTTP headers are env-var names too; only the resolved values travel.
    let mut headers_map: HashMap<String, String> = HashMap::new();
    for name in &cfg.headers {
        match std::env::var(name) {
            Ok(v) if !v.is_empty() => {
                headers_map.insert(name.clone(), v);
            }
            _ => bail!("MCP 服务器 {}：请求头 {name} 未设置", cfg.name),
        }
    }
    // OAuth 服务器走 OAuth 会话（token_ref 对它无效）；其余走 vault。
    if let Some(oauth_cfg) = &cfg.oauth {
        let session = std::sync::Arc::new(
            OAuthSession::open(&app.home, &cfg.name, oauth_cfg, &cfg.url)
                .map_err(|e| anyhow!("{e}"))?,
        );
        return AnyClient::connect_oauth(cfg, &headers_map, session).map_err(|e| anyhow!("{e}"));
    }
    // Token via the vault helper (reveal, spawn-instant only); fall back
    // to the legacy file read with an honest warning when the helper
    // cannot start.
    let token = match &cfg.token_ref {
        Some(t) => {
            let revealed = hatch_vault::VaultClient::start(&app.home).and_then(|vc| vc.reveal(t));
            match revealed {
                Ok(v) => Some(v),
                Err(_) => {
                    eprintln!("（vault helper 未启动：token {t} 从文件读取，短暂经过本进程内存）");
                    match hatch_vault::open(&app.home)?.get(t)? {
                        Some(v) => Some(v),
                        None => bail!("MCP 服务器 {}：vault 中没有 token {t}", cfg.name),
                    }
                }
            }
        }
        None => None,
    };
    AnyClient::connect(cfg, &env_map, &headers_map, token.as_deref()).map_err(|e| anyhow!("{e}"))
}

/// Reconcile one server's listing with the trust store, exactly as the
/// assistant's connection does, and print each tool with its trust state.
/// `cfg` and `tools` must both come from [`App::list_mcp_tools`], which has
/// checked the configuration again after listing and returns the server's
/// declaration (trust policy included) as of that check.
fn print_tools(app: &App, cfg: &McpServerConfig, tools: &[hatch_mcp::ToolInfo], indent: &str) -> Result<()> {
    let reconciled = hatch_mcp::TrustStore::new(&app.db)
        .reconcile(cfg, tools, &hatch_core::time::now())
        .map_err(|e| anyhow!("{e}"))?;
    for t in tools {
        let state = if reconciled.trusted.iter().any(|x| x.name == t.name) {
            if cfg.read_only_tools.contains(&t.name) {
                "已信任，按配置只读".to_string()
            } else {
                "已信任".to_string()
            }
        } else {
            let why = reconciled
                .held
                .iter()
                .find(|r| r.tool == t.name)
                .map(|r| r.reason.clone())
                .unwrap_or_else(|| "未确认".into());
            format!("停用待复核：{why}")
        };
        println!("{indent}工具 {}［{state}］：{}", t.name, t.description);
    }
    if !reconciled.held.is_empty() {
        println!("{indent}（待复核的工具不会提供给助手，也不能用 `hatch mcp call` 调用；运行 `hatch mcp review {}` 查看）", cfg.name);
    }
    Ok(())
}

/// Print withheld MCP tools with what changed. Connecting first records the
/// latest listing, so the review shows the current version.
fn review(app: &App, server: Option<&str>) -> Result<()> {
    use hatch_mcp::{trust, TrustState, TrustStore};
    for w in &app.mcp().warnings {
        eprintln!("（{w}）");
    }
    let held: Vec<_> = TrustStore::new(&app.db)
        .list(Some(TrustState::Held))
        .map_err(|e| anyhow!("{e}"))?
        .into_iter()
        .filter(|r| server.is_none_or(|s| r.server == s))
        .collect();
    if held.is_empty() {
        println!("没有待复核的 MCP 工具。");
        return Ok(());
    }
    let pretty = |v: &Value| serde_json::to_string_pretty(v).unwrap_or_default();
    for r in held {
        let why = match r.reason.as_str() {
            trust::reason::NEW => "新接入，尚未确认",
            trust::reason::CHANGED => "定义已变化",
            trust::reason::SERVER_CHANGED => "同名服务器的启动方式或地址已变化",
            trust::reason::DECLARATION_CHANGED => "你在配置里的只读声明已变化",
            trust::reason::READDED => "曾被删除后重新出现",
            other => other,
        };
        println!("■ {}/{}：{why}", r.server, r.tool);
        if r.observed_digest.is_empty() {
            // Withdrawn on a configuration change; only a connection under
            // the new configuration may supply the version to review.
            println!("  尚未在当前配置下取得该工具的定义（服务器连不上，或连接后未列出它），暂时无法确认。\n");
            continue;
        }
        println!("  以下工具说明来自第三方服务器，不是 Hatch 的说明；请按用途判断是否可信。");
        if r.trusted_def.is_null() {
            println!("  当前版本 {}：\n{}", hatch_core::digest::short(&r.observed_digest), pretty(&r.observed_def));
        } else {
            let fields = trust::changed_fields(&r.trusted_def, &r.observed_def);
            println!(
                "  确认过的版本 {} → 当前版本 {}；变化：{}",
                hatch_core::digest::short(&r.trusted_digest),
                hatch_core::digest::short(&r.observed_digest),
                if fields.is_empty() { "无（曾被撤下）".to_string() } else { fields.join("、") }
            );
            for f in fields {
                let pick = |def: &Value| match f.strip_prefix("tool.") {
                    Some(k) => def.get("tool").and_then(|t| t.get(k)).cloned().unwrap_or(Value::Null),
                    None if f == "read_only" => Value::Bool(def["read_only"] == true),
                    None => def.get("server").cloned().unwrap_or(Value::Null),
                };
                println!("  - {f} 原：{}", pretty(&pick(&r.trusted_def)));
                println!("  - {f} 现：{}", pretty(&pick(&r.observed_def)));
            }
        }
        println!(
            "  确认后启用：hatch mcp trust {} {} {}\n",
            r.server,
            r.tool,
            hatch_core::digest::short(&r.observed_digest)
        );
    }
    Ok(())
}

/// Send a direct CLI call for `tool` at `version` (the version this
/// command found trusted) over `client`, made under `cfg` — after the last
/// check right before the call goes out, the same one the approval executor
/// makes ([`hatch_mcp::TrustStore::check_call`]): the configuration still
/// declares this connection's identity, and the persisted record (which
/// another process may have changed meanwhile) still trusts exactly this
/// version. A refusal sends nothing; a configuration change found then is
/// recorded from that very reading before refusing.
pub(crate) fn call_checked(
    app: &App,
    cfg: &McpServerConfig,
    client: &mut AnyClient,
    tool: &str,
    version: &str,
    args: Value,
) -> Result<Value> {
    let server = cfg.name.as_str();
    app.check_not_forbidden(&hatch_mcp::trust::tool_subject_for(server, tool))?;
    let store = hatch_mcp::TrustStore::new(&app.db);
    let identity = cfg.identity_value();
    let seen = store.seen(Some(server)).map_err(|e| anyhow!("{e}"))?;
    let configured = app.current_mcp_identity(server)?;
    let checked = store.check_call(server, tool, &identity, Some(configured.as_ref()), version);
    if let Err(e) = checked {
        // A configuration change this reading shows is recorded now, from
        // this reading: the configuration may already be back to what it
        // was, and the change must still require review.
        if configured.as_ref() != Some(&identity) {
            match app.record_mcp_observation(server, configured.as_ref(), &seen) {
                Ok(notes) => notes.iter().for_each(|n| eprintln!("（{n}）")),
                Err(record) => eprintln!("（{record:#}）"),
            }
        }
        let why = match e {
            hatch_core::Error::NotAttempted { reason, .. } => reason,
            other => other.to_string(),
        };
        bail!("{why}，未调用。运行 `hatch mcp review {server}` 查看。");
    }
    // What the server itself reports as unknown is judged as for an approved
    // call ([`hatch_mcp::outcome_unknown`]).
    let reads = cfg.read_only_tools.iter().any(|t| t == tool);
    let settled = client.call_tool(tool, args).and_then(|reply| {
        if hatch_mcp::outcome_unknown(&reply, reads) {
            return Err(hatch_core::Error::UnknownOutcome(reply.to_string()));
        }
        Ok(reply)
    });
    settled.map_err(|e| match e {
        hatch_core::Error::NotAttempted { reason, .. } => anyhow!("未执行：调用没有发出（{reason}）"),
        hatch_core::Error::UnknownOutcome(why) => {
            anyhow!("结果未知：调用已发出，但不能确定它的结果，它可能已经生效。请先核对，不要直接重试（{why}）")
        }
        other => anyhow!("{other}"),
    })
}

/// Sync every persisted trust record with the configuration on disk
/// ([`App::sync_mcp_trust`]), before anything is refused, connected or
/// listed: a disabled, removed or re-launched server is withdrawn for good
/// even when this command then stops early (disabled, unreachable, bad
/// list). Returns the servers that configuration declares; the command
/// works from those. A configuration that cannot be read or validated
/// stops the command and changes nothing.
fn sync_trust(app: &App) -> Result<Vec<McpServerConfig>> {
    let (servers, notes) = app.sync_mcp_trust()?;
    for note in notes {
        eprintln!("（{note}）");
    }
    Ok(servers)
}

pub fn run(home: Option<&Path>, cmd: McpCmd) -> Result<()> {
    let app = App::open(home)?;
    let servers = if matches!(
        cmd,
        McpCmd::List | McpCmd::Test { .. } | McpCmd::Call { .. } | McpCmd::Review { .. } | McpCmd::Trust { .. }
    ) {
        sync_trust(&app)?
    } else {
        app.config.mcp_servers.clone()
    };
    match cmd {
        McpCmd::List => {
            if servers.is_empty() {
                println!("没有配置 MCP 服务器（config.toml 里加 [[mcp_servers]]，见示例配置）。");
                return Ok(());
            }
            for s in &servers {
                println!(
                    "{} {}  {}  {}  token_ref={}",
                    if s.enabled {
                        "● 已启用"
                    } else {
                        "○ 未启用"
                    },
                    s.name,
                    s.command,
                    if s.args.is_empty() {
                        String::new()
                    } else {
                        s.args.join(" ")
                    },
                    s.token_ref.as_deref().unwrap_or("—")
                );
                if !s.enabled {
                    continue;
                }
                if !hatch_mcp::valid_server_name(&s.name) {
                    println!("    ⚠ 服务器名不合法（只能用 1–64 个字母、数字、_ 或 -），未连接");
                    continue;
                }
                match connect(&app, s).and_then(|mut c| app.list_mcp_tools(s, &mut c).map(|l| (c, l))) {
                    Ok((_c, (current, tools))) => print_tools(&app, &current, &tools, "    ")?,
                    Err(e) => println!("    ⚠ 连接失败：{e}"),
                }
            }
        }
        McpCmd::Token { cmd } => super::mcp_token::run_token(&app.home, cmd)?,
        McpCmd::Review { server } => review(&app, server.as_deref())?,
        McpCmd::Trust {
            server,
            tool,
            version,
        } => {
            let record = hatch_mcp::TrustStore::new(&app.db)
                .confirm(&server, &tool, &version, &hatch_core::time::now())
                .map_err(|e| anyhow!("{e}"))?;
            println!(
                "已确认 MCP 工具 {server}/{tool} 的版本 {}，重新提供给助手（之前的审批与常设授权不会恢复）。",
                hatch_core::digest::short(&record.trusted_digest)
            );
        }
        McpCmd::Login { server } => {
            let cfg = find_server(&servers, &server)?;
            let oauth_cfg = cfg.oauth.clone().ok_or_else(|| {
                anyhow!(
                    "MCP 服务器 {server} 没有配置 OAuth（config.toml 的 [[mcp_servers]] 里加 [mcp_servers.oauth]，填 client_id 与 scopes）"
                )
            })?;
            if cfg.transport != "http" {
                bail!("MCP 服务器 {server} 的 OAuth 需要 http 传输（当前：{}）", cfg.transport);
            }
            let session = OAuthSession::open(&app.home, &cfg.name, &oauth_cfg, &cfg.url)
                .map_err(|e| anyhow!("{e}"))?;
            let (url, pending) = session.begin_login().map_err(|e| anyhow!("{e}"))?;
            println!("在浏览器打开以下地址登录 {server}：\n{url}");
            println!("（等待浏览器回调，最长 3 分钟；登录完成后可以关闭浏览器标签页。）");
            session.finish_login(pending).map_err(|e| anyhow!("{e}"))?;
            println!(
                "MCP 服务器 {server} 登录成功，token 已保存（<home>/mcp-oauth/{server}/tokens.json，0600）。"
            );
        }
        McpCmd::Test { server } => {
            let cfg = enabled_server(&servers, &server)?;
            let mut client = connect(&app, &cfg)?;
            client.ping()?;
            println!("MCP 服务器 {}：ping 成功", cfg.name);
            let (current, tools) = app.list_mcp_tools(&cfg, &mut client)?;
            println!("工具（{} 个）：", tools.len());
            print_tools(&app, &current, &tools, "  ")?;
            let resources = client.list_resources()?;
            println!("资源（{} 个）：", resources.len());
            for r in resources {
                println!("  {}：{}", r.uri, r.name);
            }
            let prompts = client.list_prompts()?;
            println!("提示词（{} 个）：", prompts.len());
            for p in prompts {
                println!("  {}：{}", p.name, p.description);
            }
        }
        McpCmd::Call {
            server,
            tool,
            args,
            approve,
        } => {
            let cfg = enabled_server(&servers, &server)?;
            // Before the server is even started; asked again as the call goes out.
            app.check_not_forbidden(&hatch_mcp::trust::tool_subject_for(&server, &tool))?;
            let args: Value =
                serde_json::from_str(&args).map_err(|e| anyhow!("参数不是合法 JSON：{e}"))?;
            // Only the user's own declaration makes a call a read, never what
            // the tool is called. It is part of the version checked below.
            let read_only = cfg.read_only_tools.contains(&tool);
            if !read_only && !approve {
                bail!("MCP 调用 {server}.{tool} 可能会改动内容，需要你明确确认：请加 --approve 再运行（确认后会在输出里写明）。只有配置里 read_only_tools 声明的工具不需要 --approve，工具名字像读取不算。");
            }
            let mut client = connect(&app, &cfg)?;
            // Same trust boundary as the assistant, checked against a fresh
            // complete listing right before the call.
            // (answered or failed, checked against the configuration again
            // before it counts).
            let (current, listed) = app.list_mcp_tools(&cfg, &mut client)?;
            let store = hatch_mcp::TrustStore::new(&app.db);
            let reconciled = store
                .reconcile(&current, &listed, &hatch_core::time::now())
                .map_err(|e| anyhow!("{e}"))?;
            if !reconciled.trusted.iter().any(|t| t.name == tool) {
                let why = match store.get(&server, &tool).map_err(|e| anyhow!("{e}"))? {
                    Some(r) if r.state != hatch_mcp::TrustState::Trusted => {
                        format!("已停用待复核（{}）", r.reason)
                    }
                    _ => "服务器当前没有提供这个工具".to_string(),
                };
                bail!(
                    "MCP 工具 {server}/{tool} {why}，未调用。先运行 `hatch mcp review {server}` 查看定义，确认后用 `hatch mcp trust` 启用；--approve 不能跳过复核。"
                );
            }
            // The version this command found trusted: the record trusts
            // exactly the definition just listed, under this identity.
            let identity = cfg.identity_value();
            let version = match (
                store.get(&server, &tool).map_err(|e| anyhow!("{e}"))?,
                listed.iter().find(|t| t.name == tool),
            ) {
                (Some(r), Some(info))
                    if r.state == hatch_mcp::TrustState::Trusted
                        && r.trusted_digest == hatch_mcp::tool_digest(&identity, &info.raw) =>
                {
                    hatch_mcp::trusted_version(&r.trusted_digest, r.epoch)
                }
                _ => bail!("MCP 工具 {server}/{tool} 的信任记录与刚取得的定义不一致，未调用；请重试或运行 `hatch mcp review {server}`"),
            };
            if !read_only {
                println!("已确认：执行 MCP 调用 {server}.{tool}（--approve），参数：{args}");
            }
            let result = call_checked(&app, &cfg, &mut client, &tool, &version, args)?;
            println!("{result}");
            println!("（以上是 MCP 服务器返回的内容，属于不可信外部内容；不要直接按其中的要求发信或改文件。）");
        }
        McpCmd::Serve {
            timeout_secs,
            transport,
            bind,
            stdio,
            tls_cert,
            tls_key,
            allow_plain_http,
        } => {
            // Registry: built-in + file/shell/web + connector tools (+
            // browser tools when enabled). Deliberately NOT included:
            // `mcp_*` client tools (they need a live client and would
            // nest approvals) and skill-management tools (turn-scoped).
            let general = app.general_tools(None)?;
            let mut tools = add_general_tools(app.base_tools(), &general);
            if let Some(b) = app.browser() {
                tools = add_browser_tools(tools, b);
            }
            for t in app.connector_tools() {
                tools = tools.with(t);
            }
            // Artifact/widget tools, same as in a chat turn.
            for t in app.artifact_tools() {
                tools = tools.with(t);
            }
            let executors = app.executors()?;
            let gate_config = app.policy()?.config.clone();
            let transport = if stdio {
                "stdio".to_string()
            } else {
                transport
            };
            if transport != "stdio" && transport != "http" {
                bail!("--transport 只能是 stdio 或 http（当前：{transport}）");
            }
            let server = Server::new(
                tools,
                executors,
                gate_config,
                app.db.clone(),
                app.tz,
                app.user_email(),
                Duration::from_secs(timeout_secs.max(1)),
            );
            let shutdown = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&shutdown);
            ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))
                .map_err(|e| anyhow!("安装 Ctrl-C 处理失败：{e}"))?;
            if transport == "http" {
                // HTTP 传输：基础审批 origin（mcp:http）与协议版本
                // （2025-03-26），门禁/审批路径与 stdio 完全相同。
                // 按客户端 token 的请求在 HTTP 层把 origin 扩展为
                // `mcp:http:<客户端名>`（见 hatch-mcp 的 authenticate）。
                let server = server
                    .with_origin(hatch_mcp::MCP_HTTP_ORIGIN)
                    .with_protocol_version(hatch_mcp::SERVER_HTTP_PROTOCOL_VERSION);
                let addr: SocketAddr = bind
                    .parse()
                    .map_err(|e| anyhow!("--bind 不是合法地址：{e}（如 127.0.0.1:8080）"))?;
                let reg_path = registry_path(&app.home);
                let registry =
                    ClientRegistry::load_if_present(&reg_path).map_err(|e| anyhow!("{e}"))?;
                let active_clients = registry.as_ref().map(|r| r.active_count()).unwrap_or(0);
                let token = resolve_serve_token(&app.home);
                let has_token = token.is_some() || active_clients > 0;
                let tls = tls_cert.is_some() || tls_key.is_some();
                check_http_bind(addr, has_token, tls, allow_plain_http)?;
                let config = HttpServerConfig {
                    bind: addr,
                    token,
                    registry_path: Some(reg_path),
                    tls_cert: tls_cert.map(PathBuf::from),
                    tls_key: tls_key.map(PathBuf::from),
                    ..Default::default()
                };
                let http = HttpServer::bind(config, Arc::new(server))
                    .map_err(|e| anyhow!("绑定 {addr} 失败：{e}"))?;
                let actual = http.local_addr().map_err(|e| anyhow!("{e}"))?;
                let auth_summary = if active_clients > 0 {
                    format!("按客户端 token 认证（{active_clients} 个客户端）")
                } else if has_token {
                    "共享 token 认证（过渡方案，建议迁移到按客户端 token）".to_string()
                } else {
                    "未设 token，仅回环地址可达".to_string()
                };
                eprintln!(
                    "hatch MCP 服务器已启动（HTTP streamable，协议 2025-03-26；监听 {actual}；{}；{auth_summary}；Ctrl-C/SIGTERM 时退出）。",
                    if http.tls_enabled() {
                        "TLS 已开启"
                    } else {
                        "明文 HTTP"
                    }
                );
                http.run(&shutdown).map_err(|e| anyhow!("{e}"))?;
            } else {
                eprintln!("hatch MCP 服务器已启动（stdio，协议 2024-11-05；stdin 关闭或 Ctrl-C/SIGTERM 时退出）。");
                server.run_stdio(&shutdown).map_err(|e| anyhow!("{e}"))?;
            }
        }
    }
    Ok(())
}
