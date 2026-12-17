//! Wiring: config → database, router, connectors, executors, policy.

use crate::config::{home_dir, AppConfig, ResolvedModel};
use anyhow::{anyhow, bail, Context, Result};
use chrono_tz::Tz;
use hatch_agent::ChildRegistry;
use hatch_browser::{Broker, BrowserConfig};
use hatch_connectors::calendar::google::GoogleCalendar;
use hatch_connectors::mail::fixture::{FileOutbox, FixtureMailbox};
use hatch_connectors::mail::gmail::{GmailConfig, GmailSender};
use hatch_connectors::mail::imap::{ImapConfig, ImapSource};
use hatch_connectors::mail::smtp::{SmtpConfig, SmtpSender};
use hatch_connectors::{MailSender, MailSource};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_llm::provider::{AnthropicMessages, Gemini, OpenAiCompatible, OpenAiResponses};
use hatch_llm::{ChatModel, Router, Workload};
use hatch_mcp::{AnyClient, McpCallExecutor, OAuthSession, ToolInfo};
use hatch_plan::PlanApproveExecutor;
use hatch_policy::{ActionClass, AttentionPolicy, Autonomy, Gatekeeper, PolicyConfig};
use hatch_sandbox::{HelperCmd, Limits as SandboxLimits, Sandbox, SandboxMode};
use hatch_skills::{registry::SkillRegistry, Skill};
use hatch_store::{params, Db};
use hatch_tools::builtin::GeneralTools;
use hatch_tools::web::{FetchLimits, SearxBackend};
use hatch_tools::{
    BrowserClickExecutor, BrowserOpenExecutor, ConnectorCallExecutor, CreateEventExecutor,
    CreateGoogleEventExecutor, ExecCommandExecutor, ExecutorRegistry, FetchUrlExecutor,
    SendEmailExecutor, WebSearchExecutor, Workspace, WriteFileExecutor,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Hidden subcommand under which the `hatch` binary acts as the sandbox helper.
pub const HELPER_SUBCOMMAND: &str = "__sandbox-helper";

/// Wake signal for the resident task worker (P0 product closed
/// loop): one flag + condvar, shared through [`App`]. An HTTP
/// approve / resume sets the flag so the worker's sweep runs
/// immediately instead of waiting out its poll interval; the sweep
/// itself is still the fallback, so a wake that arrives from another
/// process (CLI approve, CLI consume) lands within one interval.
/// The flag is sticky until a sweep consumes it — waking with no
/// worker listening is a harmless no-op.
#[derive(Debug, Default)]
pub struct TaskWaker {
    flag: std::sync::Mutex<bool>,
    cond: std::sync::Condvar,
}

impl TaskWaker {
    pub fn new() -> Arc<Self> {
        Arc::new(TaskWaker {
            flag: std::sync::Mutex::new(false),
            cond: std::sync::Condvar::new(),
        })
    }

    /// Signal the worker: a task became runnable.
    pub fn wake(&self) {
        let mut flag = self.flag.lock().unwrap_or_else(|e| e.into_inner());
        *flag = true;
        self.cond.notify_all();
    }

    /// Sleep until woken or `timeout` passes. Consumes the flag, so
    /// a wake that arrived while the worker was busy still triggers
    /// exactly one prompt sweep afterwards. Returns true when woken.
    pub fn wait(&self, timeout: std::time::Duration) -> bool {
        let mut flag = self.flag.lock().unwrap_or_else(|e| e.into_inner());
        if *flag {
            *flag = false;
            return true;
        }
        let (mut guard, _) = self
            .cond
            .wait_timeout(flag, timeout)
            .unwrap_or_else(|e| e.into_inner());
        let woken = *guard;
        *guard = false;
        woken
    }
}

pub struct App {
    pub home: PathBuf,
    pub config: AppConfig,
    /// Shared by threads: the MCP server runs each `tools/call` on a
    /// worker thread, so it needs an owned handle to the same database.
    pub db: Arc<Db>,
    pub tz: Tz,
    /// Wake signal for the resident task worker (P0 product closed
    /// loop). Always present; waking with no worker listening is a
    /// no-op.
    pub task_waker: Arc<TaskWaker>,
    /// One broker per process, shared by the browser tools and executors.
    browser: OnceLock<Option<Arc<Broker>>>,
    /// MCP servers, connected lazily on first use (chat only).
    mcp: OnceLock<McpSetup>,
    /// Shared executor for approved `mcp_call` payloads.
    pub mcp_executor: Arc<McpCallExecutor>,
    /// Set in a sub-agent child process: the versions of the tools its
    /// parent offers. The child's scratch database has no trust records,
    /// so MCP tools are offered only at exactly these versions instead.
    pub mcp_trusted_versions: Option<std::collections::BTreeMap<String, String>>,
    /// Shared executor for approved `connector_call` payloads.
    pub connector_executor: Arc<ConnectorCallExecutor>,
    /// Sub-agents running in this process (async delegation): run id →
    /// cancel token + owner. Chat, the daemon and the transport runner
    /// share this one registry; child processes get their own (empty)
    /// registry over their scratch database.
    pub subagent_registry: Arc<ChildRegistry>,
}

/// The identity each MCP server has under the configuration on disk right
/// now (see [`McpCallExecutor::with_config_identity`]): a long-running
/// process re-reads it before every approved call.
///
/// Read through [`AppConfig::load_current`], the same reader every other
/// MCP entry point uses: a missing, unparsable or invalid configuration
/// (duplicate server names, …) is an error — the call is refused and no
/// trust record changes — never a guess at which entry is meant.
fn configured_mcp_identity(home: &Path) -> hatch_mcp::ConfigIdentity {
    let path = home.join("config.toml");
    Arc::new(move |server: &str| -> hatch_core::Result<Option<serde_json::Value>> {
        current_mcp_identity(&path, server).map_err(|e| hatch_core::Error::Config(format!("{e:#}")))
    })
}

/// The identity `server` has under the configuration at `path` now, or
/// `None` when that configuration does not declare it as an enabled,
/// validly named server (it is then withdrawn, as by
/// [`hatch_mcp::TrustStore::sync_config`]).
fn current_mcp_identity(path: &Path, server: &str) -> Result<Option<serde_json::Value>> {
    Ok(current_mcp_server(path, server)?.map(|s| s.identity_value()))
}

/// How the configuration at `path` declares `server` now — its identity
/// and its trust policy (`trust_new_tools`) from one reading — or `None`
/// when it does not declare it as an enabled, validly named server.
fn current_mcp_server(path: &Path, server: &str) -> Result<Option<hatch_mcp::McpServerConfig>> {
    let config = AppConfig::load_current(path)?;
    Ok(config
        .mcp_servers
        .into_iter()
        .find(|s| s.enabled && s.name == server && hatch_mcp::valid_server_name(&s.name)))
}

/// One line per server [`hatch_mcp::TrustStore::sync_config`] withdrew.
fn sync_notes(report: Vec<(String, usize, bool)>) -> Vec<String> {
    report
        .into_iter()
        .map(|(server, n, configured)| {
            if configured {
                format!("MCP 服务器 {server} 的启动方式或地址已变化，其 {n} 个工具已撤下，重新连接后需复核")
            } else {
                format!("MCP 服务器 {server} 已不在配置中（或已停用），其 {n} 个工具已撤下；重新启用后需复核")
            }
        })
        .collect()
}

/// Connected MCP servers and the tools they offer.
///
/// The connection (clients, what each server listed) is made once per
/// process; *which* listed tools are offered is read from the trust store
/// on every call, so a tool withdrawn later in the process (by an
/// approved call's re-check, `hatch mcp review`, or another process) stops
/// being offered at once and a re-confirmed tool comes back under its new
/// epoch.
pub struct McpSetup {
    pub clients: Arc<std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<AnyClient>>>>>,
    /// Every tool each connected server listed at connect time, in order.
    pub listed: Vec<(String, ToolInfo)>,
    /// Each connected server's identity under this process's config.
    pub identities: HashMap<String, serde_json::Value>,
    pub warnings: Vec<String>,
    db: Arc<Db>,
}

impl McpSetup {
    /// Registry labels shared by tools of different servers (e.g. `lab` /
    /// `eu_lookup` and `lab_eu` / `lookup` are both `mcp_lab_eu_lookup`).
    /// The model could not tell them apart, so neither is offered.
    fn colliding(&self, server: &str, name: &str) -> bool {
        let label = hatch_mcp::McpTool::tool_name(server, name);
        self.listed
            .iter()
            .filter(|(s, t)| hatch_mcp::McpTool::tool_name(s, &t.name) == label)
            .count()
            > 1
    }

    /// The trust epoch `info` is offered under right now, or `None` when
    /// it is not trusted at this exact definition (or its registry label
    /// collides with another server's tool).
    fn trusted_epoch(&self, server: &str, info: &ToolInfo) -> Option<i64> {
        if self.colliding(server, &info.name) {
            return None;
        }
        let identity = self.identities.get(server)?;
        let digest = hatch_mcp::tool_digest(identity, &info.raw);
        let record = hatch_mcp::TrustStore::new(&self.db).get(server, &info.name).ok()??;
        record.trusts(&digest).then_some(record.epoch)
    }

    /// Listed tools trusted at their current version: the only ones offered.
    pub fn tools(&self) -> Vec<(String, ToolInfo)> {
        self.listed
            .iter()
            .filter(|(server, info)| self.trusted_epoch(server, info).is_some())
            .cloned()
            .collect()
    }

    /// Tools of connected servers withheld until the user reviews them
    /// (`hatch mcp review`).
    pub fn held(&self) -> Vec<hatch_mcp::TrustRecord> {
        hatch_mcp::TrustStore::new(&self.db)
            .list(Some(hatch_mcp::TrustState::Held))
            .unwrap_or_default()
            .into_iter()
            .filter(|r| self.identities.contains_key(&r.server))
            .collect()
    }

    /// The registry tool for one offered server tool, or `None` when it is
    /// not offered (unknown, withheld for review, or removed).
    pub fn tool(&self, server: &str, name: &str) -> Option<Arc<dyn hatch_tools::Tool>> {
        let (_, info) = self.listed.iter().find(|(s, t)| s == server && t.name == name)?;
        let epoch = self.trusted_epoch(server, info)?;
        let client = self.clients.lock().ok()?.get(server).cloned()?;
        let identity = self.identities.get(server)?.clone();
        Some(hatch_mcp::mcp_tool(server, identity, info.clone(), epoch, client))
    }

    /// Registry tools for every offered server tool, in listing order.
    pub fn registry_tools(&self) -> Vec<Arc<dyn hatch_tools::Tool>> {
        self.listed
            .iter()
            .filter_map(|(server, info)| self.tool(server, &info.name))
            .collect()
    }
}

/// Per-command model limits.
#[derive(Clone, Debug, Default)]
pub struct Limits {
    pub max_calls: Option<u64>,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<String>,
}

/// Build one model client. When `proxy_url` is set, every model
/// talks to the inference proxy instead of its own `base_url`, and
/// no API key is needed from the agent side: the client sends a
/// placeholder bearer token that the proxy replaces with the real
/// upstream key (or passes through when the proxy has none).
pub fn build_model(m: &ResolvedModel, proxy_url: Option<&str>) -> Result<Arc<dyn ChatModel>> {
    build_configured_model(m, proxy_url, None, true)
}

/// Build an offline judge client with a request deadline and frozen sampling.
pub fn build_eval_judge_model(
    m: &ResolvedModel,
    proxy_url: Option<&str>,
    request_timeout: std::time::Duration,
) -> Result<Arc<dyn ChatModel>> {
    build_configured_model(m, proxy_url, Some(request_timeout), false)
}

fn build_configured_model(
    m: &ResolvedModel,
    proxy_url: Option<&str>,
    request_timeout: Option<std::time::Duration>,
    buffered_temperature_fallback: bool,
) -> Result<Arc<dyn ChatModel>> {
    let (base_url, key) = match proxy_url {
        Some(url) => (url.to_string(), "proxy".to_string()),
        None => {
            let key = m.api_key.clone().ok_or_else(|| {
                anyhow!(
                    "model `{}`: environment variable {} is not set",
                    m.cfg.name,
                    m.cfg.api_key_env
                )
            })?;
            (m.cfg.base_url.clone(), key)
        }
    };
    Ok(match m.cfg.provider.as_str() {
        "openai_compatible" | "openai_chat" => {
            let mut client = OpenAiCompatible::new(&m.cfg.name, &base_url, &m.cfg.model, key)
                .with_context_window(m.cfg.context_window);
            client.timeout = request_timeout.unwrap_or(client.timeout);
            Arc::new(client)
        }
        "openai_responses" => {
            let mut client = OpenAiResponses::new(&m.cfg.name, &base_url, &m.cfg.model, key)
                .with_context_window(m.cfg.context_window);
            client.timeout = request_timeout.unwrap_or(client.timeout);
            if !buffered_temperature_fallback {
                client = client.without_buffered_temperature_fallback();
            }
            Arc::new(client)
        }
        "anthropic" => {
            let mut client = AnthropicMessages::new(&m.cfg.name, &base_url, &m.cfg.model, key)
                .with_context_window(m.cfg.context_window);
            client.timeout = request_timeout.unwrap_or(client.timeout);
            Arc::new(client)
        }
        "gemini" => {
            let mut client = Gemini::new(&m.cfg.name, &base_url, &m.cfg.model, key)
                .with_context_window(m.cfg.context_window);
            client.timeout = request_timeout.unwrap_or(client.timeout);
            Arc::new(client)
        }
        p => bail!("unknown provider {p}"),
    })
}

/// Build a router from configuration (also used per job run by the daemon).
pub fn build_router(config: &AppConfig, home: &Path, limits: Limits) -> Result<Router> {
    let resolved = config.resolved_models();
    if resolved.is_empty() {
        bail!(
            "没有配置模型。请在 {} 中配置 [[models]]，或设置环境变量 {}、{}、{}",
            home.join("config.toml").display(),
            crate::config::ENV_BASE_URL,
            crate::config::ENV_MODEL,
            crate::config::ENV_API_KEY
        );
    }
    let env_mode = resolved.len() == 1 && resolved[0].cfg.name == "env";
    let mut by_name: HashMap<String, Arc<dyn ChatModel>> = HashMap::new();
    let mut order = Vec::new();
    let proxy_url = {
        let p = config.inference.proxy_url.trim();
        if p.is_empty() {
            None
        } else {
            Some(p.to_string())
        }
    };
    for m in &resolved {
        by_name.insert(m.cfg.name.clone(), build_model(m, proxy_url.as_deref())?);
        order.push(m.cfg.name.clone());
    }
    let chain = |names: &[String]| -> Result<Vec<Arc<dyn ChatModel>>> {
        let names: Vec<String> = if names.is_empty() || env_mode {
            order.clone()
        } else {
            names.to_vec()
        };
        names
            .iter()
            .map(|n| {
                by_name
                    .get(n)
                    .cloned()
                    .ok_or_else(|| anyhow!("[routing] refers to unknown model `{n}`"))
            })
            .collect()
    };
    let r = &config.routing;
    let mut router = Router::new(chain(&[])?)
        .with_grader_max_tokens(config.limits.effective_grader_max_tokens()?)
        .route(Workload::Main, chain(&r.main)?)
        .route(Workload::Triage, chain(&r.triage)?)
        .route(Workload::Draft, chain(&r.draft)?)
        .route(Workload::Compaction, chain(&r.compaction)?)
        .route(Workload::MemoryFlush, chain(&r.memory_flush)?)
        .route(Workload::Brief, chain(&r.brief)?)
        .route(Workload::Feed, chain(&r.feed)?);
    for (w, ttl) in &r.cache_ttl_secs {
        if let Some(w) = Workload::parse(w) {
            router = router.with_cache_ttl(w, *ttl);
        }
    }
    if !r.fallback.is_empty() {
        let mut rules: std::collections::HashMap<Workload, Vec<hatch_llm::FallbackRule>> =
            std::collections::HashMap::new();
        for f in &r.fallback {
            // Config validation already checked these parse; skip (never
            // panic) if a caller built the config by hand.
            if let (Some(w), Some(t), Some(a)) = (
                Workload::parse(&f.workload),
                hatch_llm::LadderTrigger::parse(&f.trigger),
                hatch_llm::LadderAction::parse(&f.action),
            ) {
                rules.entry(w).or_default().push(hatch_llm::FallbackRule { trigger: t, action: a });
            }
        }
        // Overrides layer onto the default ladder: a workload/trigger
        // not mentioned keeps its default action.
        let mut table = hatch_llm::FallbackTable::default();
        for (w, rs) in rules {
            table = table.with_rules(w, rs);
        }
        router = router.with_fallback_table(table);
    }
    if let Some(n) = limits.max_calls {
        router = router.with_max_calls(n);
    }
    if let Some(limit) = config.limits.max_output_tokens_per_run {
        router = router.with_max_output_tokens(limit);
    }
    if let Some(t) = limits.max_tokens {
        router = router.with_default_max_tokens(t);
    }
    if let Some(e) = limits.reasoning_effort {
        router = router.with_reasoning_effort(e);
    }
    Ok(router)
}

/// Which mail sender `[mail] sender` selects. Anything unrecognized
/// (including the default `"outbox"`) stays on the local outbox, so
/// real mail only ever leaves when the user explicitly configures
/// `"smtp"` or `"gmail"`; a dry run (`force_outbox`) overrides both.
#[derive(Debug, PartialEq, Eq)]
enum SenderKind {
    Outbox,
    Smtp,
    Gmail,
}

fn sender_kind(force_outbox: bool, configured: &str) -> SenderKind {
    if force_outbox {
        return SenderKind::Outbox;
    }
    match configured {
        "smtp" => SenderKind::Smtp,
        "gmail" => SenderKind::Gmail,
        _ => SenderKind::Outbox,
    }
}

impl App {
    pub fn open(home_override: Option<&Path>) -> Result<App> {
        let home = home_dir(home_override);
        let db = Db::open(&home.join("hatch.db")).context("opening database")?;
        Self::open_with_db(Some(&home), Arc::new(db))
    }

    /// Like [`App::open`], but with a caller-provided database. A sub-agent
    /// child process opens this way with a scratch database, so it can
    /// reuse the config, router and tool wiring without ever writing to
    /// the shared database.
    pub fn open_with_db(home_override: Option<&Path>, db: Arc<Db>) -> Result<App> {
        let home = home_dir(home_override);
        let config = AppConfig::load(&home.join("config.toml"))?;
        config.validate()?;
        let tz = hatch_core::time::parse_tz(&config.user.timezone)?;
        Ok(App {
            home: home.clone(),
            config,
            db: Arc::clone(&db),
            tz,
            browser: OnceLock::new(),
            mcp: OnceLock::new(),
            mcp_executor: Arc::new(McpCallExecutor::new().with_config_identity(configured_mcp_identity(&home))),
            mcp_trusted_versions: None,
            connector_executor: Arc::new(ConnectorCallExecutor::new(&home)),
            subagent_registry: Arc::new(ChildRegistry::new(db)),
            task_waker: TaskWaker::new(),
        })
    }

    pub fn user_email(&self) -> String {
        if !self.config.user.email.is_empty() {
            self.config.user.email.clone()
        } else {
            self.config.mail.username.clone()
        }
    }

    pub fn router(&self, limits: Limits) -> Result<Router> {
        build_router(&self.config, &self.home, limits)
    }

    pub fn default_limits(&self) -> Limits {
        Limits {
            max_calls: self.config.limits.max_calls_per_run,
            max_tokens: self.config.limits.max_tokens,
            reasoning_effort: self.config.limits.effective_reasoning_effort(),
        }
    }

    /// Persist usage records (tokens only — no prices are invented).
    pub fn record_usage(&self, router: &Router, now: &Timestamp) -> Result<()> {
        for r in router.take_records() {
            self.db
                .conn()
                .execute(
                    "INSERT INTO usage_log(ts, workload, model, prompt_tokens, completion_tokens, cached_tokens) VALUES(?1,?2,?3,?4,?5,?6)",
                    params![
                        to_rfc3339(now),
                        r.workload.as_str(),
                        r.model,
                        r.usage.prompt_tokens as i64,
                        r.usage.completion_tokens as i64,
                        r.usage.cached_tokens as i64
                    ],
                )
                .map_err(|e| anyhow!(e.to_string()))?;
        }
        Ok(())
    }

    pub fn policy(&self) -> Result<Gatekeeper> {
        let mut cfg = PolicyConfig::default();
        for (k, v) in &self.config.policy {
            let class = ActionClass::parse(k)?;
            let want = Autonomy::parse(v)?;
            let got = cfg.set(class, want);
            if got != want {
                eprintln!("提示：{k} 的自主度上限为 {got:?}，已从 {want:?} 下调");
            }
        }
        Ok(Gatekeeper::new(cfg))
    }

    pub fn attention(&self) -> AttentionPolicy {
        let a = &self.config.attention;
        AttentionPolicy {
            quiet_start: a.quiet_start,
            quiet_end: a.quiet_end,
            daily_budget: a.daily_budget,
            tz: self.tz,
        }
    }

    fn mail_password(&self) -> Result<String> {
        let var = &self.config.mail.password_env;
        std::env::var(var).ok().filter(|v| !v.is_empty()).ok_or_else(|| {
            anyhow!("环境变量 {var} 未设置。126/163 邮箱请使用“授权码”（设置 → POP3/SMTP/IMAP 中生成），不是登录密码")
        })
    }

    pub fn outbox_dir(&self) -> PathBuf {
        let d = PathBuf::from(&self.config.mail.outbox_dir);
        if d.is_absolute() {
            d
        } else {
            self.home.join(d)
        }
    }

    /// Mail sender. `force_outbox` (dry-run) guarantees nothing leaves the machine.
    pub fn sender(&self, force_outbox: bool) -> Result<Arc<dyn MailSender>> {
        let m = &self.config.mail;
        match sender_kind(force_outbox, &m.sender) {
            SenderKind::Outbox => Ok(Arc::new(FileOutbox::new(
                &self.outbox_dir(),
                &self.user_email(),
            )?)),
            SenderKind::Smtp => Ok(Arc::new(SmtpSender::new(
                SmtpConfig {
                    host: m.smtp_host.clone(),
                    port: m.smtp_port,
                    username: m.username.clone(),
                    from: self.user_email(),
                },
                self.mail_password()?,
            ))),
            // Real Gmail via the gws helper (same sender the M2 Gmail
            // task path injects). Still approval-gated: only the
            // SendEmailExecutor ever calls it, after user approval.
            SenderKind::Gmail => Ok(Arc::new(GmailSender::new(GmailConfig::cli_path()))),
        }
    }

    /// P2 ranking knobs from `[agent] salience_half_life_days`.
    pub fn ranking_config(&self) -> hatch_memory::RankingConfig {
        hatch_memory::RankingConfig::from_days(self.config.agent.salience_half_life_days)
    }

    /// Browser settings from `[browser]`.
    pub fn browser_config(&self) -> BrowserConfig {
        let b = &self.config.browser;
        let mut c = BrowserConfig::new(&self.home);
        if !b.chromium_path.trim().is_empty() {
            c.chromium_path = Some(PathBuf::from(b.chromium_path.trim()));
        }
        if !b.profiles_dir.trim().is_empty() {
            c.profiles_dir = PathBuf::from(b.profiles_dir.trim());
        }
        if !b.ca_bundle.trim().is_empty() {
            c.ca_bundle = Some(PathBuf::from(b.ca_bundle.trim()));
        }
        c.headless = b.headless;
        c.max_tabs = b.max_tabs.max(1);
        c.idle_timeout = std::time::Duration::from_secs(b.idle_timeout_secs.max(30));
        c.blocklist = b.blocklist.clone();
        c.allow_loopback = b.allow_loopback;
        c.ignore_cert_errors = b.ignore_cert_errors;
        c.launch_timeout = std::time::Duration::from_secs(b.launch_timeout_secs.max(5));
        c
    }

    /// The process-wide browser broker, if `[browser] enabled = true`.
    pub fn browser(&self) -> Option<Arc<Broker>> {
        self.browser
            .get_or_init(|| {
                self.config
                    .browser
                    .enabled
                    .then(|| Arc::new(Broker::new(self.browser_config())))
            })
            .clone()
    }

    /// A broker regardless of `enabled` (for `hatch browser` management commands).
    pub fn browser_for_management(&self) -> Arc<Broker> {
        self.browser()
            .unwrap_or_else(|| Arc::new(Broker::new(self.browser_config())))
    }

    /// Skill registry over `$HATCH_HOME/skills` and `./skills`.
    pub fn skill_registry(&self) -> SkillRegistry {
        SkillRegistry::from_home(&self.home)
    }

    /// Skills active for this turn: `[skills] load` from config plus
    /// names activated with `hatch skills load` / the `load_skill` tool.
    /// A skill that fails to load is reported and skipped, never fatal.
    pub fn active_skills(&self) -> Vec<Skill> {
        let reg = self.skill_registry();
        let mut names = self.config.skills.load.clone();
        for n in hatch_skills::registry::active_skills(&self.home) {
            if !names.contains(&n) {
                names.push(n);
            }
        }
        let mut out = Vec::new();
        for n in names {
            match reg.load(&n) {
                Ok(s) => out.push(s),
                Err(e) => eprintln!("（技能 {n} 加载失败：{e}，已跳过）"),
            }
        }
        out
    }

    /// The one entry to MCP trust for every command and process: read the
    /// configuration on disk now ([`AppConfig::load_current`]) and sync
    /// every persisted trust record with it — removed, disabled and
    /// re-launched servers are withdrawn for good (epoch, approvals,
    /// grants) before anything is refused, connected, listed or granted.
    /// Returns the servers that configuration declares, and one note per
    /// withdrawal. When it cannot be read or validated this errs and syncs
    /// nothing: an unknown configuration withdraws nothing and calls
    /// nothing.
    pub fn sync_mcp_trust(&self) -> Result<(Vec<hatch_mcp::McpServerConfig>, Vec<String>)> {
        let trust = hatch_mcp::TrustStore::new(&self.db);
        // Snapshot first: what this reading shows is recorded from it, but
        // never over a record another process changed after it was taken.
        let seen = trust.seen(None).map_err(|e| anyhow!("无法读取 MCP 工具信任记录：{e}"))?;
        let config = AppConfig::load_current(&self.home.join("config.toml"))
            .context("无法读取或校验当前配置，MCP 服务器暂不可用（信任记录保持不变）")?;
        let report = trust
            .sync_config_seen(&config.mcp_servers, Some(&seen), &hatch_core::time::now())
            .map_err(|e| anyhow!("无法核对 MCP 服务器身份：{e}"))?;
        Ok((config.mcp_servers, sync_notes(report)))
    }

    /// Record a configuration reading for one server (`configured`, taken
    /// right after `seen`) in the trust records, from that reading itself —
    /// never by reading the configuration again, which may already show the
    /// old state. Used wherever a check has just seen a server removed,
    /// disabled or re-launched. Returns one note per withdrawal.
    pub fn record_mcp_observation(
        &self,
        server: &str,
        configured: Option<&serde_json::Value>,
        seen: &hatch_mcp::Seen,
    ) -> Result<Vec<String>> {
        let n = hatch_mcp::TrustStore::new(&self.db)
            .sync_server_seen(server, configured, Some(seen), &hatch_core::time::now())
            .map_err(|e| anyhow!("无法记录 MCP 服务器 {server} 的配置变化：{e}"))?;
        Ok(if n > 0 { sync_notes(vec![(server.to_string(), n, configured.is_some())]) } else { Vec::new() })
    }

    /// The identity `server` has under the configuration on disk now
    /// (read and validated as by [`App::sync_mcp_trust`]); `None` when it
    /// is not declared as an enabled, validly named server. Errs when the
    /// configuration cannot be read or validated.
    pub fn current_mcp_identity(&self, server: &str) -> Result<Option<serde_json::Value>> {
        current_mcp_identity(&self.home.join("config.toml"), server)
            .context("无法读取或校验当前配置，MCP 服务器暂不可用（信任记录保持不变）")
    }

    /// List a server's tools (every page) over `client`, made under `cfg`.
    /// Whether the listing answered or failed, the configuration must still
    /// declare the server with `cfg`'s identity before the result counts: a
    /// change found then takes precedence (it is synced, and nothing from
    /// this listing is recorded). Every place in this crate that records a
    /// listing goes through here.
    ///
    /// Returns the server's declaration as of that check together with the
    /// listing: reconcile the listing under the returned configuration, not
    /// `cfg`, so the trust policy for first-seen tools (`trust_new_tools`)
    /// is the one in effect after the listing, not the one read before it.
    pub fn list_mcp_tools(
        &self,
        cfg: &hatch_mcp::McpServerConfig,
        client: &mut AnyClient,
    ) -> Result<(hatch_mcp::McpServerConfig, Vec<ToolInfo>)> {
        let listed = client.list_tools();
        // A sub-agent child records nothing and syncs nothing; it offers
        // only the versions its parent passed down.
        let current = if self.mcp_trusted_versions.is_none() {
            self.mcp_still_current(cfg)?
        } else {
            cfg.clone()
        };
        let listed = listed.map_err(|e| anyhow!("tools/list 失败：{e}"))?;
        Ok((current, listed))
    }

    /// Check again, after a request that may take a while (a listing),
    /// that the configuration on disk still declares `cfg`'s server with
    /// `cfg`'s identity, before what that request returned is recorded or
    /// acted on, and return that declaration (whose other settings, such
    /// as `trust_new_tools`, may have changed meanwhile and now apply).
    /// When the identity differs (or the configuration cannot be read),
    /// nothing from that connection may be used; a change this reading
    /// confirms is recorded right away, from this reading.
    pub fn mcp_still_current(&self, cfg: &hatch_mcp::McpServerConfig) -> Result<hatch_mcp::McpServerConfig> {
        let seen = hatch_mcp::TrustStore::new(&self.db)
            .seen(Some(&cfg.name))
            .map_err(|e| anyhow!("无法读取 MCP 工具信任记录，未使用该 MCP 连接：{e}"))?;
        let current = current_mcp_server(&self.home.join("config.toml"), &cfg.name)
            .context("无法读取或校验当前配置，MCP 服务器暂不可用（信任记录保持不变）")
            .context("未使用该 MCP 连接")?;
        let now = current.as_ref().map(|s| s.identity_value());
        match current {
            Some(current) if now.as_ref() == Some(&cfg.identity_value()) => return Ok(current),
            _ => {}
        }
        // Confirmed by this reading: record it now, from this reading.
        self.record_mcp_observation(&cfg.name, now.as_ref(), &seen)?;
        bail!(
            "MCP 服务器 {} 的配置在请求期间已变化（删除、停用或改了启动方式），这条连接返回的内容未被使用",
            cfg.name
        )
    }

    /// Connect enabled MCP servers once per process (stdio or HTTP).
    /// A server that fails to connect is reported in `warnings` and
    /// skipped; the agent keeps running without its tools.
    ///
    /// Tokens are resolved through the vault helper (`reveal`): the value
    /// lives in this process only between reveal and child spawn / header
    /// construction, and is dropped right after. When the helper cannot
    /// start, the legacy file read is used and a warning is recorded
    /// (honest fallback, not a silent one). Header values for HTTP
    /// servers are resolved from the environment by *name* (`cfg.headers`).
    pub fn mcp(&self) -> &McpSetup {
        self.mcp.get_or_init(|| {
            let mut clients: HashMap<String, Arc<std::sync::Mutex<AnyClient>>> = HashMap::new();
            let mut listed_all: Vec<(String, ToolInfo)> = Vec::new();
            let mut identities: HashMap<String, serde_json::Value> = HashMap::new();
            let mut warnings: Vec<String> = Vec::new();
            let trust = hatch_mcp::TrustStore::new(&self.db);
            let now = hatch_core::time::now();
            let vault = hatch_vault::open(&self.home).ok();
            let vault_client = hatch_vault::VaultClient::start(&self.home).ok();
            let mut helper_warned = false;
            // The configuration on disk now, not the snapshot this process
            // started with: a process that connects late must not sync the
            // shared trust records back to an older configuration. Every
            // trust record is synced with it before anything is connected,
            // so removed, disabled and re-launched servers are withdrawn even
            // if they cannot be reached. When it cannot be read or validated,
            // nothing is synced and nothing is connected: an unreadable file
            // is not an empty server list. (A sub-agent child syncs nothing;
            // it offers only the versions its parent passed down.)
            // No config.toml at all: nothing configured to connect, and
            // nothing worth a warning (but nothing is synced either).
            let config_exists = self.home.join("config.toml").exists();
            let servers = if self.mcp_trusted_versions.is_some() {
                match AppConfig::load_current(&self.home.join("config.toml")) {
                    Ok(c) => c.mcp_servers,
                    Err(e) => {
                        if config_exists {
                            warnings.push(format!("无法读取当前配置，未连接任何 MCP 服务器：{e:#}"));
                        }
                        Vec::new()
                    }
                }
            } else {
                match self.sync_mcp_trust() {
                    Ok((servers, notes)) => {
                        warnings.extend(notes);
                        servers
                    }
                    Err(e) => {
                        if config_exists {
                            warnings.push(format!("未连接任何 MCP 服务器：{e:#}"));
                        }
                        Vec::new()
                    }
                }
            };
            for cfg in servers.iter().filter(|s| s.enabled) {
                if !hatch_mcp::valid_server_name(&cfg.name) {
                    warnings.push(format!(
                        "MCP 服务器名 {:?} 不合法（只能用 1–64 个字母、数字、_ 或 -），未连接",
                        cfg.name
                    ));
                    continue;
                }
                let mut env_map: HashMap<String, String> = HashMap::new();
                for name in &cfg.env {
                    match std::env::var(name) {
                        Ok(v) if !v.is_empty() => {
                            env_map.insert(name.clone(), v);
                        }
                        _ => warnings
                            .push(format!("MCP 服务器 {}：环境变量 {name} 未设置", cfg.name)),
                    }
                }
                // HTTP headers are env-var names too; only the resolved
                // values travel, and they are never logged.
                let mut headers_map: HashMap<String, String> = HashMap::new();
                for name in &cfg.headers {
                    match std::env::var(name) {
                        Ok(v) if !v.is_empty() => {
                            headers_map.insert(name.clone(), v);
                        }
                        _ => {
                            warnings.push(format!("MCP 服务器 {}：请求头 {name} 未设置", cfg.name))
                        }
                    }
                }
                let token = cfg.token_ref.as_ref().and_then(|t| {
                    // Preferred: reveal from the helper (spawn-instant only).
                    if let Some(vc) = &vault_client {
                        if let Ok(v) = vc.reveal(t) {
                            return Some(v);
                        }
                    }
                    // Fallback: legacy file read (warn once, honestly).
                    if !helper_warned {
                        helper_warned = true;
                        warnings.push(
                            "vault helper 未启动：MCP token 将从文件读取（短暂经过本进程内存）"
                                .into(),
                        );
                    }
                    vault.as_ref().and_then(|v| v.get(t).ok()).flatten()
                });
                if cfg.token_ref.is_some() && token.is_none() && cfg.oauth.is_none() {
                    warnings.push(format!(
                        "MCP 服务器 {}：vault 中没有 token {}",
                        cfg.name,
                        cfg.token_ref.as_deref().unwrap_or("")
                    ));
                }
                // OAuth 服务器走 OAuth 会话（token_ref 对它无效）；其余
                // 走原来的 vault token 路径。
                let connected = if let Some(oauth_cfg) = &cfg.oauth {
                    match OAuthSession::open(&self.home, &cfg.name, oauth_cfg, &cfg.url) {
                        Ok(session) => {
                            AnyClient::connect_oauth(cfg, &headers_map, Arc::new(session))
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    AnyClient::connect(cfg, &env_map, &headers_map, token.as_deref())
                };
                match connected {
                    // The listing may take a while; whether it answers or
                    // fails, the configuration must still declare this
                    // server as connected before its result counts.
                    Ok(mut client) => match self.list_mcp_tools(cfg, &mut client) {
                        // Reconcile with the trust store before anything is
                        // offered: only tools trusted at their current
                        // version reach the model. A store failure offers
                        // nothing from this server. First sightings follow
                        // the trust policy read after the listing.
                        Ok((current, listed)) => match self.reconcile_mcp(&trust, &current, &listed, &now) {
                            Ok(reconciled) => {
                                for r in &reconciled.held {
                                    warnings.push(format!(
                                        "MCP 服务器 {}：工具 {} 已停用待复核（{}），运行 `hatch mcp review` 查看",
                                        cfg.name, r.tool, r.reason
                                    ));
                                }
                                listed_all.extend(listed.into_iter().map(|t| (cfg.name.clone(), t)));
                                let identity = cfg.identity_value();
                                let arc = Arc::new(std::sync::Mutex::new(client));
                                self.mcp_executor.register(&cfg.name, identity.clone(), arc.clone());
                                identities.insert(cfg.name.clone(), identity);
                                clients.insert(cfg.name.clone(), arc);
                            }
                            Err(e) => warnings.push(format!(
                                "MCP 服务器 {}：无法核对工具信任记录，未提供其工具：{e}",
                                cfg.name
                            )),
                        },
                        Err(e) => warnings.push(format!("MCP 服务器 {}：{e:#}", cfg.name)),
                    },
                    Err(e) => warnings.push(format!("MCP 服务器 {}：连接失败：{e}", cfg.name)),
                }
            }
            let setup = McpSetup {
                clients: Arc::new(std::sync::Mutex::new(clients)),
                listed: listed_all,
                identities,
                warnings,
                db: self.db.clone(),
            };
            let mut collisions: Vec<String> = setup
                .listed
                .iter()
                .filter(|(s, t)| setup.colliding(s, &t.name))
                .map(|(s, t)| hatch_mcp::McpTool::tool_name(s, &t.name))
                .collect();
            collisions.sort();
            collisions.dedup();
            let mut setup = setup;
            for label in collisions {
                setup.warnings.push(format!(
                    "多个 MCP 服务器的工具都显示为 {label}，助手无法区分，均未提供；请修改其中一个服务器的名称"
                ));
            }
            setup
        })
    }

    /// Decide which listed tools of one server may be offered: through the
    /// trust store, or — in a sub-agent child — only at the versions the
    /// parent offers (the child records nothing).
    fn reconcile_mcp(
        &self,
        trust: &hatch_mcp::TrustStore,
        cfg: &hatch_mcp::McpServerConfig,
        listed: &[ToolInfo],
        now: &Timestamp,
    ) -> hatch_core::Result<hatch_mcp::Reconciled> {
        let Some(parent) = &self.mcp_trusted_versions else {
            return trust.reconcile(cfg, listed, now);
        };
        let identity = cfg.identity_value();
        let mut out = hatch_mcp::Reconciled::default();
        for info in listed {
            let digest = hatch_mcp::tool_digest(&identity, &info.raw);
            let name = hatch_mcp::McpTool::tool_name(&cfg.name, &info.name);
            // The parent's version is `<digest>#e<epoch>`; offer the tool
            // only at exactly that definition, under the parent's epoch.
            let inherited = parent
                .get(&name)
                .and_then(|v| hatch_mcp::split_trusted_version(v))
                .filter(|(d, _)| *d == digest)
                .map(|(_, epoch)| epoch);
            if let Some(epoch) = inherited {
                // The child's executor re-checks against this store.
                trust.inherit(cfg, info, epoch, now)?;
                out.epochs.insert(info.name.clone(), epoch);
                out.trusted.push(info.clone());
            }
        }
        Ok(out)
    }

    pub fn executors(&self, force_outbox: bool) -> Result<ExecutorRegistry> {
        self.executors_with_sender(force_outbox, None)
    }

    /// Like `executors`, but the send executor uses the given sender
    /// instead of the configured one. M2: an approval bound to a
    /// Gmail task is executed with a `GmailSender`, so the invite is
    /// really sent — the default sender is the fixture outbox, which
    /// would silently swallow it into a file.
    pub fn executors_with_sender(
        &self,
        force_outbox: bool,
        sender: Option<Arc<dyn MailSender>>,
    ) -> Result<ExecutorRegistry> {
        let sender = match sender {
            Some(s) => s,
            None => self.sender(force_outbox)?,
        };
        let mut reg = ExecutorRegistry::new()
            .with(Arc::new(SendEmailExecutor::new(sender, &self.user_email())))
            .with(Arc::new(CreateEventExecutor))
            .with(Arc::new(CreateGoogleEventExecutor::new(Arc::new(
                GoogleCalendar::new(hatch_connectors::gws_cli::cli_path()),
            ))))
            .with(Arc::new(WriteFileExecutor))
            .with(Arc::new(ExecCommandExecutor {
                sandbox: Arc::new(self.sandbox()?),
            }))
            .with(Arc::new(FetchUrlExecutor {
                limits: self.fetch_limits(),
            }))
            .with(Arc::new(
                hatch_artifacts::executor::CreateArtifactExecutor::new(self.artifacts_dir())
                    .with_quota(self.config.artifact_quota()),
            ))
            .with(Arc::new(hatch_artifacts::executor::ShareArtifactExecutor {
                root: self.artifacts_dir(),
            }))
            .with(Arc::new(
                hatch_artifacts::executor::DeliverArtifactExecutor {
                    root: self.artifacts_dir(),
                },
            ));
        let mcp: Arc<dyn hatch_tools::ActionExecutor> = self.mcp_executor.clone();
        reg = reg.with(mcp);
        let connectors: Arc<dyn hatch_tools::ActionExecutor> = self.connector_executor.clone();
        reg = reg.with(connectors);
        // Plan approvals: applying an approved decision flips the plan to
        // `approved`. The executor records the configured user name as the
        // decider (`cli` when unset — same rule as `hatch plan approve`).
        let decided_by = if self.config.user.name.trim().is_empty() {
            "cli".to_string()
        } else {
            self.config.user.name.clone()
        };
        reg = reg.with(Arc::new(PlanApproveExecutor::new(decided_by)));
        // Scheduled-job changes proposed by the schedule tools. The
        // create executor only accepts kinds the engine registers.
        reg = reg
            .with(Arc::new(hatch_tools::CreateJobExecutor::new(
                crate::sched::job_kinds(),
            )))
            .with(Arc::new(hatch_tools::DeleteJobExecutor));
        // ask_user questions live in the approval queue; the executor
        // settles an approved question by echoing the answer note.
        reg = reg.with(Arc::new(hatch_tools::AskUserExecutor));
        if let Some(b) = self.browser() {
            reg = reg
                .with(Arc::new(BrowserOpenExecutor { broker: b.clone() }))
                .with(Arc::new(BrowserClickExecutor { broker: b }));
        }
        if !self.config.web.search_url.is_empty() {
            reg = reg.with(Arc::new(WebSearchExecutor {
                backend: Arc::new(SearxBackend {
                    base_url: self.config.web.search_url.clone(),
                }),
            }));
        }
        Ok(reg)
    }

    /// Connector manifests directory: `$HATCH_HOME/connectors`, or
    /// `$HATCH_CONNECTORS_DIR` when set.
    pub fn connectors_dir(&self) -> PathBuf {
        hatch_connectors::framework::default_dir(&self.home)
    }

    /// Versioned artifacts live under `$HATCH_HOME/artifacts/<id>/v<n>/`.
    pub fn artifacts_dir(&self) -> PathBuf {
        self.home.join("artifacts")
    }

    /// The pipe transport's directories (`[transports]` overrides, else
    /// `$HATCH_HOME/transports/pipe/{inbox,outbox,processed,failed}`).
    pub fn pipe_dirs(&self) -> hatch_transports::PipeDirs {
        let mut dirs = hatch_transports::PipeDirs::default_under(&self.home);
        let t = &self.config.transports;
        if !t.pipe_inbox_dir.trim().is_empty() {
            dirs.inbox = PathBuf::from(t.pipe_inbox_dir.trim());
        }
        if !t.pipe_outbox_dir.trim().is_empty() {
            dirs.outbox = PathBuf::from(t.pipe_outbox_dir.trim());
        }
        dirs
    }

    /// Per-chat state (`$HATCH_HOME/chats/<chat-id>/`).
    pub fn chat_store(&self) -> hatch_transports::ChatStore {
        hatch_transports::ChatStore::new(&self.home)
    }

    /// Device capability manifests (`$HATCH_HOME/devices/`).
    pub fn capability_store(&self) -> hatch_transports::CapabilityStore {
        hatch_transports::CapabilityStore::new(&self.home)
    }

    /// Artifact/widget tools for the chat agent and the MCP server
    /// (`show_options`, `create_artifact`, `share_artifact`). They go
    /// through the same gate → approval queue → executor path as every
    /// other tool; the CLI's own `hatch artifact` commands use the store
    /// directly instead.
    pub fn artifact_tools(&self) -> Vec<Arc<dyn hatch_tools::Tool>> {
        hatch_artifacts::tools::artifact_tools(&self.artifacts_dir())
    }

    /// Tools offered by installed connectors (`connector_<name>_<op>`).
    /// A manifest that fails to parse is skipped with a warning; the agent
    /// keeps running without its tools.
    pub fn connector_tools(&self) -> Vec<Arc<dyn hatch_tools::Tool>> {
        hatch_tools::connector_tools(&self.connectors_dir())
    }

    pub fn fetch_limits(&self) -> FetchLimits {
        FetchLimits {
            max_bytes: self.config.web.fetch_max_kb.max(1) * 1024,
            ..FetchLimits::default()
        }
    }

    /// The command sandbox. The helper is this very binary, re-executed with
    /// the hidden `__sandbox-helper` subcommand.
    pub fn sandbox(&self) -> Result<Sandbox> {
        let s = &self.config.sandbox;
        let mode = SandboxMode::parse(&s.mode)?;
        let helper = match mode {
            SandboxMode::Namespaces => Some(HelperCmd {
                program: std::env::current_exe()?,
                prefix_args: vec![HELPER_SUBCOMMAND.into()],
            }),
            SandboxMode::None => None,
        };
        Ok(Sandbox {
            mode,
            helper,
            limits: SandboxLimits {
                cpu_secs: s.cpu_secs,
                memory_mb: s.memory_mb,
                file_size_mb: s.file_size_mb,
                max_processes: s.max_processes,
                ..SandboxLimits::default()
            },
            max_output: s.max_output_kb.max(1) * 1024,
        })
    }

    /// The workspace: `--workspace` overrides `[workspace] root`; none = file/shell tools off.
    pub fn workspace(&self, override_dir: Option<&Path>) -> Result<Option<Workspace>> {
        let root = match override_dir {
            Some(p) => p.to_path_buf(),
            None if self.config.workspace.root.trim().is_empty() => return Ok(None),
            None => PathBuf::from(self.config.workspace.root.trim()),
        };
        Ok(Some(Workspace::new(&root)?))
    }

    pub fn general_tools(&self, override_dir: Option<&Path>) -> Result<GeneralTools> {
        Ok(GeneralTools {
            workspace: self.workspace(override_dir)?,
            web_fetch: self.config.web.fetch,
            search_backend: (!self.config.web.search_url.is_empty())
                .then(|| format!("searxng:{}", self.config.web.search_url)),
            max_command_timeout_secs: self.config.sandbox.max_timeout_secs,
        })
    }

    pub fn source(&self, fixture: Option<&Path>) -> Result<Box<dyn MailSource>> {
        let m = &self.config.mail;
        let fixture = fixture.map(Path::to_path_buf).or_else(|| {
            (m.source == "fixture" && !m.fixture_path.is_empty())
                .then(|| PathBuf::from(&m.fixture_path))
        });
        if let Some(p) = fixture {
            let account = if self.user_email().is_empty() {
                "fixture".to_string()
            } else {
                self.user_email()
            };
            return Ok(Box::new(FixtureMailbox::load(&account, &p)?));
        }
        if m.username.is_empty() {
            bail!("[mail] username 未配置");
        }
        Ok(Box::new(ImapSource::new(
            ImapConfig {
                host: m.imap_host.clone(),
                port: m.imap_port,
                username: m.username.clone(),
                mailbox: m.mailbox.clone(),
                send_id: ImapConfig::needs_id(&m.imap_host),
            },
            self.mail_password()?,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_model_overrides_config_and_never_touches_disk() {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var(crate::config::ENV_BASE_URL, "http://127.0.0.1:9/v1");
        std::env::set_var(crate::config::ENV_MODEL, "test-model");
        std::env::set_var(crate::config::ENV_API_KEY, "sk-test-not-real-123456");
        let app = App::open(Some(dir.path())).unwrap();
        let router = app
            .router(Limits {
                max_calls: Some(2),
                max_tokens: Some(800),
                reasoning_effort: None,
            })
            .unwrap();
        assert_eq!(router.chain(Workload::Triage)[0].name(), "env:test-model");
        std::env::remove_var(crate::config::ENV_BASE_URL);
        std::env::remove_var(crate::config::ENV_MODEL);
        std::env::remove_var(crate::config::ENV_API_KEY);
        assert!(
            app.router(app.default_limits()).is_err(),
            "no models without env or config"
        );
        assert!(!dir.path().join("config.toml").exists());
        // Default sender is the outbox, never SMTP.
        app.sender(false).unwrap();
        assert!(app.outbox_dir().exists());
    }

    #[test]
    fn sender_kind_selects_gmail_only_when_configured() {
        assert_eq!(sender_kind(false, "gmail"), SenderKind::Gmail);
        assert_eq!(sender_kind(false, "smtp"), SenderKind::Smtp);
        assert_eq!(sender_kind(false, "outbox"), SenderKind::Outbox);
        assert_eq!(sender_kind(false, ""), SenderKind::Outbox);
        assert_eq!(sender_kind(false, "carrier-pigeon"), SenderKind::Outbox);
        // A dry run never sends for real, whatever is configured.
        assert_eq!(sender_kind(true, "gmail"), SenderKind::Outbox);
        assert_eq!(sender_kind(true, "smtp"), SenderKind::Outbox);
    }
}
