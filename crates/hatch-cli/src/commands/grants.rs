//! `hatch grants ...`

use crate::app::App;
use anyhow::Result;
use chrono::Duration;
use clap::Subcommand;
use hatch_core::time::fmt_local;
use hatch_policy::{ActionClass, GrantStore, NewGrant};
use std::path::Path;

#[derive(Subcommand)]
pub enum GrantsCmd {
    /// 新增常设授权，例如：--class send_message --to "*@corp.com" --days 30
    Add {
        #[arg(long)]
        class: String,
        /// 收件人模式（可多次）：精确地址、*@domain 或 *。third_party_call
        /// 类写 MCP 工具：mcp:<服务器>/<工具>、mcp:<服务器>/*（该服务器当前
        /// 已确认的全部工具）或 *；只覆盖创建时已确认的工具版本
        #[arg(long = "to")]
        to: Vec<String>,
        #[arg(long)]
        max_uses: Option<i64>,
        #[arg(long)]
        days: Option<i64>,
        /// 允许在“源自外部内容”的场景下也自动执行（谨慎）
        #[arg(long)]
        allow_tainted: bool,
        #[arg(long, default_value = "")]
        note: String,
    },
    List,
    Revoke {
        id: String,
    },
}

pub fn run(home: Option<&Path>, cmd: GrantsCmd) -> Result<()> {
    let app = App::open(home)?;
    let s = GrantStore::new(&app.db);
    let now = hatch_core::time::now();
    match cmd {
        GrantsCmd::Add {
            class,
            to,
            max_uses,
            days,
            allow_tainted,
            note,
        } => {
            let g = NewGrant {
                class: ActionClass::parse(&class)?,
                recipients: to,
                max_uses,
                allow_when_tainted: allow_tainted,
                expires_at: days.map(|d| now + Duration::days(d)),
                note,
            };
            // Bound to the policy the user granted it under: a later policy
            // change voids it instead of silently carrying it over. A
            // third-party tool grant is also bound to the confirmed version
            // of each tool it covers, so a later definition (or a tool
            // added later) is not covered even before first use.
            // The trust records are synced with the configuration on disk
            // first (as every MCP entry point does), so only versions
            // confirmed under the servers' current identities can be bound:
            // a tool trusted under an older launch command or address is
            // withdrawn, not granted. An unreadable or invalid configuration
            // refuses the grant.
            let mut bindings = std::collections::BTreeMap::new();
            if g.class == ActionClass::ThirdPartyCall {
                let (_, notes) = app.sync_mcp_trust()?;
                for note in notes {
                    eprintln!("（{note}）");
                }
                bindings = hatch_mcp::TrustStore::new(&app.db).grant_bindings(&g.recipients)?;
            }
            let covered: Vec<String> = bindings.keys().filter_map(|k| k.strip_prefix("tool:")).map(str::to_owned).collect();
            bindings.insert(hatch_policy::POLICY_SUBJECT.to_string(), app.policy()?.config.version());
            let id = s.add_bound(&g, &bindings, &now)?;
            println!("已添加 {id}");
            if !covered.is_empty() {
                println!("覆盖以下已确认版本的 MCP 工具（之后定义变化或新增的工具不在其内）：{}", covered.join("、"));
            }
            if allow_tainted {
                println!("⚠ 注意：此授权在回复外部来信时也会自动执行，请确认收件人范围足够窄。");
            }
        }
        GrantsCmd::List => {
            for g in s.list()? {
                let state = if g.is_active(&now) {
                    "有效"
                } else {
                    "失效"
                };
                let exp = g
                    .expires_at
                    .map(|e| fmt_local(&e, &app.tz))
                    .unwrap_or_else(|| "不过期".into());
                println!(
                    "{}  [{state}] {}  → {}  已用 {}/{}  到期 {exp}{}",
                    g.id,
                    g.class.as_str(),
                    g.recipients.join(", "),
                    g.used,
                    g.max_uses
                        .map(|m| m.to_string())
                        .unwrap_or_else(|| "∞".into()),
                    if g.allow_when_tainted {
                        "  [含外部内容场景]"
                    } else {
                        ""
                    }
                );
            }
        }
        GrantsCmd::Revoke { id } => {
            s.revoke(&id)?;
            println!("已撤销 {id}");
        }
    }
    Ok(())
}
