//! `hatch-calendar-mcp` — one calendar as an MCP server over stdio, plus the
//! commands that keep the on-device calendar filled: `.ics` import and CalDAV
//! sync. Reads only, unless started with `--allow-write`.

use anyhow::{bail, Context, Result};
use clap::{Args as ClapArgs, Parser, Subcommand, ValueEnum};
use hatch_connectors::caldav::client::validate_server_url;
use hatch_connectors::calendar::ics::parse_ics;
use hatch_connectors::{
    gws_cli, CaldavClient, CaldavState, CalendarRepo, GoogleCalendar, Keep, SyncEngine, SyncSettings, VaultHttp,
};
use hatch_core::time::{fmt_local, parse_tz};
use hatch_office::mcp::{
    calendar::{import_events, CalendarService, Store},
    hatch_home, serve,
};
use hatch_store::Db;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Provider {
    /// 本机日历（可用 CalDAV 双向同步）
    Local,
    /// 通过 HATCH_GWS_CLI 指定的程序访问 Google 主日历
    Google,
}

/// 日历 MCP 服务：不带子命令时由 [[mcp_servers]] 启动，经标准输入输出通信
#[derive(Parser)]
#[command(name = "hatch-calendar-mcp", version)]
struct Args {
    #[arg(long, value_enum, default_value = "local", global = true)]
    provider: Provider,
    /// Google 账号的邮箱地址（--provider google 必填）。每次读写前都会核对实际登录的账号，不一致就不执行
    #[arg(long)]
    account: Option<String>,
    /// 允许新建日程；不写时不提供写入工具
    #[arg(long)]
    allow_write: bool,
    #[arg(long, default_value = "Asia/Shanghai", global = true)]
    timezone: String,
    /// 本服务自己的数据目录，默认 $HATCH_HOME/mcp/calendar
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 导入 .ics 文件（单向；重复导入会更新，不会重复添加）
    Import { file: PathBuf },
    /// 从旧版 hatch 的数据库复制本机日程（只读取旧库；使用 CalDAV 时请直接同步，不要复制）
    ImportDb { file: PathBuf },
    /// 与 CalDAV 服务器双向同步
    Sync {
        #[command(flatten)]
        server: CaldavArgs,
        /// 只列出会发生的变化，不写入也不推送
        #[arg(long)]
        dry_run: bool,
    },
    /// 列出未解决的同步冲突
    Conflicts,
    /// 处理一个冲突：local 恢复本地版本（下次同步推送），server 接受服务器版本
    Resolve {
        uid: String,
        #[arg(long, value_enum)]
        keep: KeepArg,
    },
    /// 同步状态（不访问网络）
    Status {
        #[command(flatten)]
        server: CaldavArgs,
    },
}

#[derive(ClapArgs)]
struct CaldavArgs {
    /// CalDAV 服务器地址（https）
    #[arg(long, env = "HATCH_CALDAV_URL")]
    url: String,
    #[arg(long, env = "HATCH_CALDAV_USERNAME", default_value = "")]
    username: String,
    /// vault 里的令牌名；这里只写名字，不写令牌本身
    #[arg(long, default_value = "caldav")]
    token_ref: String,
    /// 只同步这一个日历
    #[arg(long)]
    calendar_url: Option<String>,
    /// 允许 http，仅限本机地址
    #[arg(long)]
    allow_http: bool,
}

impl CaldavArgs {
    fn settings(self) -> Result<SyncSettings> {
        validate_server_url(&self.url, self.allow_http)?;
        if !hatch_vault::is_valid_name(&self.token_ref) {
            bail!("无效的 token_ref：{}", self.token_ref);
        }
        let mut settings = SyncSettings::new(&self.url, &self.username, &self.token_ref);
        settings.calendar_url = self.calendar_url;
        Ok(settings)
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum KeepArg {
    Local,
    Server,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let tz = parse_tz(&args.timezone)?;
    if args.cmd.is_some() && args.provider != Provider::Local {
        bail!("这些命令只用于本机日历（--provider local）");
    }
    let dir = args.data_dir.unwrap_or_else(|| hatch_home().join("mcp").join("calendar"));
    let db = Db::open(&dir.join("calendar.db"))?;
    let Some(cmd) = args.cmd else {
        let store = match args.provider {
            Provider::Local => Store::Local,
            Provider::Google => {
                let account = args.account.unwrap_or_default().trim().to_ascii_lowercase();
                if !account.contains('@') {
                    bail!("--provider google 需要 --account <完整的邮箱地址>");
                }
                let helper = gws_cli::cli_path();
                Store::Google { api: Box::new(GoogleCalendar::new(helper.clone(), &account)), account, helper }
            }
        };
        let service = CalendarService { db, tz, store, allow_write: args.allow_write };
        serve(&service, std::io::stdin().lock(), std::io::stdout().lock())?;
        return Ok(());
    };
    match cmd {
        Cmd::Import { file } => {
            let text = std::fs::read_to_string(&file).with_context(|| format!("读取 {}", file.display()))?;
            let source = file.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            let events = parse_ics(&text, &tz, &source)?;
            let repo = CalendarRepo::new(&db);
            for e in &events {
                repo.upsert(e)?;
            }
            println!("已导入 {} 个日程", events.len());
        }
        Cmd::ImportDb { file } => println!("已复制 {} 个日程", import_events(&file, &db)?),
        Cmd::Sync { server, dry_run } => {
            let settings = server.settings()?;
            let vault = hatch_vault::VaultClient::start(&hatch_home()).context("启动 vault helper")?;
            let http = VaultHttp::new(vault, settings.token_ref.clone());
            let client = CaldavClient::new(&settings.server_url, Box::new(http))?;
            println!("{}", SyncEngine::new(&db, tz, client, settings).sync(dry_run)?.summary());
        }
        Cmd::Conflicts => {
            let list = CaldavState::new(&db).list_conflicts(true)?;
            if list.is_empty() {
                println!("没有未解决的同步冲突。");
            }
            for c in list {
                let local = c.local_event().map_or_else(
                    || "（本地已删除）".into(),
                    |e| format!("“{}” {} — {}", e.title, fmt_local(&e.starts_at, &tz), fmt_local(&e.ends_at, &tz)),
                );
                println!(
                    "{}  [{}]\n  本地版本：{local}\n  处理：hatch-calendar-mcp resolve {} --keep local|server",
                    c.uid, c.kind, c.uid
                );
            }
        }
        Cmd::Resolve { uid, keep } => {
            let keep = match keep {
                KeepArg::Local => Keep::Local,
                KeepArg::Server => Keep::Server,
            };
            println!("{}", CaldavState::new(&db).resolve(&uid, keep)?);
        }
        Cmd::Status { server } => {
            let st = CaldavState::new(&db).status(&server.settings()?)?;
            println!("CalDAV 服务器：{}  token_ref：{}", st.server_url, st.token_ref);
            for (url, c) in &st.calendars {
                println!("  {url}  最近同步：{}", c.last_sync_at.as_deref().unwrap_or("从未"));
            }
            println!(
                "待推送：新增 {}、修改 {}、删除 {}；未解决冲突 {} 个",
                st.pending_new, st.pending_edit, st.pending_delete, st.open_conflicts
            );
        }
    }
    Ok(())
}
