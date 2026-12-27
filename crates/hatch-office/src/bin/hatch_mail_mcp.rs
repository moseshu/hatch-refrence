//! `hatch-mail-mcp` — one mailbox as an MCP server over stdio.
//!
//! Reads only, unless started with `--allow-send`. The password is taken from
//! `MCP_TOKEN` (set by hatch from the vault entry named by `token_ref`) or
//! from the environment variable named by `--password-env`; it is never an
//! argument.

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use hatch_connectors::mail::gmail::{GmailConfig, GmailMailbox, GmailSender};
use hatch_connectors::mail::imap::{ImapConfig, ImapSource};
use hatch_connectors::mail::smtp::{SmtpConfig, SmtpSender};
use hatch_connectors::MailSource;
use hatch_core::time::parse_tz;
use hatch_office::mcp::{hatch_home, mail::{MailService, Outgoing}, serve};
use hatch_store::Db;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Provider {
    /// IMAP 收信、SMTP 发信（隐式 TLS）
    Imap,
    /// 通过 HATCH_GWS_CLI 指定的程序访问 Gmail
    Gmail,
}

/// 邮箱 MCP 服务：由 [[mcp_servers]] 启动，经标准输入输出通信
#[derive(Parser)]
#[command(name = "hatch-mail-mcp", version)]
struct Args {
    #[arg(long, value_enum, default_value = "imap")]
    provider: Provider,
    /// 邮箱地址：读取这个邮箱，也从它发信。Gmail 每次收发前都会核对实际登录的账号，不一致就不执行
    #[arg(long)]
    account: String,
    /// 允许发信；不写时不提供发信工具
    #[arg(long)]
    allow_send: bool,
    #[arg(long)]
    imap_host: Option<String>,
    #[arg(long, default_value_t = 993)]
    imap_port: u16,
    #[arg(long)]
    smtp_host: Option<String>,
    #[arg(long, default_value_t = 465)]
    smtp_port: u16,
    /// 登录名，默认与邮箱地址相同
    #[arg(long)]
    username: Option<String>,
    /// 存放密码（授权码）的环境变量名；token_ref 提供的 MCP_TOKEN 优先
    #[arg(long, default_value = "HATCH_MAIL_PASSWORD")]
    password_env: String,
    #[arg(long, default_value = "INBOX")]
    mailbox: String,
    /// Gmail 同步时使用的搜索条件，如 is:unread
    #[arg(long)]
    query: Option<String>,
    #[arg(long, default_value = "Asia/Shanghai")]
    timezone: String,
    /// 本服务自己的数据目录，默认 $HATCH_HOME/mcp/mail
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

fn password(var: &str) -> Result<String> {
    ["MCP_TOKEN", var]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|p| !p.is_empty()))
        .with_context(|| format!("没有邮箱密码：请配置 token_ref，或设置环境变量 {var}"))
}

fn main() -> Result<()> {
    let args = Args::parse();
    let account = args.account.trim().to_ascii_lowercase();
    if !account.contains('@') {
        bail!("--account 需要完整的邮箱地址");
    }
    let (source, outgoing): (Box<dyn MailSource + Send>, Option<Outgoing>) = match args.provider {
        Provider::Imap => {
            let host = args.imap_host.context("IMAP 邮箱需要 --imap-host")?;
            let username = args.username.unwrap_or_else(|| account.clone());
            let password = password(&args.password_env)?;
            let outgoing = match (args.allow_send, args.smtp_host) {
                (false, _) => None,
                (true, None) => bail!("--allow-send 需要同时指定 --smtp-host"),
                (true, Some(host)) => Some(Outgoing {
                    sender: Box::new(SmtpSender::new(
                        SmtpConfig {
                            host,
                            port: args.smtp_port,
                            username: username.clone(),
                            from: account.clone(),
                        },
                        password.clone(),
                    )),
                    readable: false,
                    replies: true,
                    errors_are_final: true,
                    helper: None,
                }),
            };
            let config = ImapConfig {
                send_id: ImapConfig::needs_id(&host),
                host,
                port: args.imap_port,
                username,
                mailbox: args.mailbox.clone(),
            };
            (Box::new(ImapSource::new(config, password)), outgoing)
        }
        Provider::Gmail => {
            let cli = GmailConfig::cli_path();
            let source = GmailMailbox::new(
                GmailConfig { query: args.query, cli: cli.clone(), ..Default::default() },
                &account,
            );
            let outgoing = args.allow_send.then(|| Outgoing {
                sender: Box::new(GmailSender::new(cli.clone(), &account)),
                readable: true,
                replies: false,
                errors_are_final: false,
                helper: Some(cli),
            });
            (Box::new(source), outgoing)
        }
    };
    // One mailbox, one database: the position mail was read up to counts in
    // that mailbox only.
    let file = hatch_core::ids::stable_id("mail", &[&account, &args.mailbox]);
    let dir = args.data_dir.unwrap_or_else(|| hatch_home().join("mcp").join("mail"));
    let service = MailService {
        db: Db::open(&dir.join(format!("{file}.db")))?,
        account,
        tz: parse_tz(&args.timezone)?,
        source: Mutex::new(source),
        outgoing,
    };
    serve(&service, std::io::stdin().lock(), std::io::stdout().lock())?;
    Ok(())
}
