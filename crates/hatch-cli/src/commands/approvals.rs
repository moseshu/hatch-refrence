//! `hatch approvals ...`

use crate::app::App;
use anyhow::Result;
use clap::{Subcommand, ValueEnum};
use hatch_core::time::fmt_local;
use hatch_policy::{ApprovalQueue, ApprovalStatus, ChangeOp};
use std::path::Path;

#[derive(Subcommand)]
pub enum ApprovalsCmd {
    /// 列出待审批（--all 列出全部）
    List {
        #[arg(long)]
        all: bool,
    },
    /// 查看审批详情（将要执行的确切内容）
    Show { id: String },
    /// 批准并执行
    Approve {
        id: String,
        #[arg(long, default_value = "")]
        note: String,
        /// 只在模拟环境里执行；没有模拟方式的动作不会执行，审批保持待决
        #[arg(long)]
        dry_run: bool,
        /// 知晓重复风险，独立新增一笔：它可能重复一笔结果未知或已生效的写入，仍要另做一笔。只对这个审批有效，原来那笔仍需对账
        #[arg(long)]
        independent: bool,
    },
    /// 拒绝
    Reject {
        id: String,
        #[arg(long, default_value = "")]
        note: String,
    },
    /// 审批历史
    History {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// 列出执行中或结果未知、等待你对账的动作（审批、直接动作、计划步骤；相同动作在对账前不会再次执行）
    Unsettled,
    /// 对账一个结果未知的动作：核实后说明它是否已生效（按 unsettled 列出的审批 ID 或执行 ID）
    Settle {
        key: String,
        /// applied：已生效（保留原动作身份，之后读回核验）；not-applied：未生效（相同动作可再次执行）
        outcome: Option<Settled>,
        /// 该动作仍显示为执行中，但执行它的进程已不在：先将其标为结果未知
        #[arg(long)]
        interrupted: bool,
        /// 所属会话（多个会话有同名动作时必填，见 unsettled 的输出）
        #[arg(long)]
        owner: Option<String>,
        #[arg(long, default_value = "")]
        note: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Settled {
    Applied,
    NotApplied,
}

pub fn run(home: Option<&Path>, cmd: ApprovalsCmd) -> Result<()> {
    let app = App::open(home)?;
    let q = ApprovalQueue::new(&app.db);
    let now = hatch_core::time::now();
    q.expire_due(&now)?;
    match cmd {
        ApprovalsCmd::List { all } => {
            let list = q.list(if all {
                None
            } else {
                Some(ApprovalStatus::Pending)
            })?;
            if list.is_empty() {
                println!("没有{}审批。", if all { "" } else { "待处理的" });
            }
            for a in list {
                println!(
                    "{}  [{}]  {}  （{} 到期）",
                    a.id,
                    a.status.as_str(),
                    a.title,
                    fmt_local(&a.expires_at, &app.tz)
                );
            }
        }
        ApprovalsCmd::Show { id } => {
            let view = q.proposal_history(&id, &now)?;
            let a = &view.approval;
            println!(
                "{} — {}\n状态：{}  类别：{}  来源：{}",
                a.id,
                a.title,
                a.status.as_str(),
                a.class.as_str(),
                a.origin
            );
            println!(
                "创建：{}  到期：{}",
                fmt_local(&a.created_at, &app.tz),
                fmt_local(&a.expires_at, &app.tz)
            );
            println!("需要确认的原因：");
            for r in &a.reasons {
                println!("  - {r}");
            }
            println!("\n{}\n", a.preview);
            if view.versions.len() > 1 {
                println!("版本（同一笔操作，只有最新版可以决定）：");
                for v in &view.versions {
                    println!(
                        "  第 {} 版  {}  [{}]{}{}",
                        v.version,
                        v.id,
                        v.status.as_str(),
                        if v.cancelled { "  已取消" } else { "" },
                        if v.id == a.id { "  ← 当前查看" } else { "" }
                    );
                    for c in v.changes.iter().flatten() {
                        let show = |x: &Option<serde_json::Value>| {
                            x.as_ref().map(|x| x.to_string()).unwrap_or_default()
                        };
                        let (before, after) = (show(&c.before), show(&c.after));
                        match c.op {
                            ChangeOp::Add => println!("      {}: 新增 {after}", c.path),
                            ChangeOp::Remove => println!("      {}: 删除（原为 {before}）", c.path),
                            ChangeOp::Replace => println!("      {}: {before} → {after}", c.path),
                        }
                    }
                }
            }
            if let Some(c) = &view.cancelled {
                println!("已取消：{}（{}）", fmt_local(&c.at, &app.tz), c.origin);
            }
            if !view.payload_intact {
                println!("⚠ 内容校验失败：payload 在提交后被修改，批准也不会执行。");
            }
        }
        ApprovalsCmd::Approve { id, note, dry_run, independent } => {
            // P0 (approval unification): the CLI, the HTTP API and
            // the worker recovery path share one service — the plan
            // version check, the cancellation guard and the executor
            // selection live there now, not in each caller.
            use super::approval_service::{ApprovalService, ServiceOutcome};
            let service = ApprovalService::new(&app);
            let outcome = if independent {
                let by = format!("cli:{}", app.user_email());
                service.approve_independent(&id, &note, dry_run, &by, &now)?
            } else {
                service.approve_and_execute(&id, &note, dry_run, &now)?
            };
            match outcome {
                ServiceOutcome::Executed(r) => println!("已执行：{r}"),
                ServiceOutcome::AlreadyDone(r) => println!("此前已执行过，未重复：{r}"),
                ServiceOutcome::Ambiguous(r) => println!("结果未知，可能已经生效，请先核对，不要直接重做：{r}"),
                ServiceOutcome::Failed(r) => println!("执行失败：{r}"),
                ServiceOutcome::Invalidated(r) => println!("未执行，审批已失效：{r}"),
                ServiceOutcome::Refused(r) => println!("{r}"),
            }
        }
        ApprovalsCmd::Reject { id, note } => {
            use super::approval_service::ApprovalService;
            match ApprovalService::new(&app).reject(&id, &note, &now)? {
                Ok(s) => println!("{id} → {}", s.as_str()),
                Err(why) => anyhow::bail!(why),
            }
        }
        ApprovalsCmd::Unsettled => {
            let open = hatch_plan::reconcile::unsettled(&app.db)?;
            if open.is_empty() {
                println!("没有结果未知的动作。");
            }
            for u in open {
                println!("{}  [{}]  {}  {}  {}", u.subject, u.owner, u.state, u.detail, u.since);
            }
        }
        ApprovalsCmd::Settle {
            key,
            outcome,
            interrupted,
            owner,
            note,
        } => {
            // One entry for every kind of action (an approval, a direct
            // action, a plan step carried out directly), named by its
            // approval id or execution id; each settles every record it
            // left in one transaction, and repeating it is harmless.
            if interrupted {
                let execution =
                    hatch_plan::reconcile::interrupted(&app.db, &key, owner.as_deref(), &now)?;
                println!("{execution} → 结果未知（执行进程已中断）");
            }
            let Some(outcome) = outcome else {
                if interrupted {
                    return Ok(());
                }
                anyhow::bail!("请说明 {key} 是否已生效：applied 或 not-applied");
            };
            let applied = outcome == Settled::Applied;
            let (subject, done) = hatch_plan::reconcile::reconcile(
                &app.db,
                &key,
                owner.as_deref(),
                applied,
                &note,
                &now,
            )?;
            let words = if applied {
                "已生效（保留原动作，不会重复执行）"
            } else {
                "未生效（相同动作可再次执行）"
            };
            match done {
                hatch_policy::Reconciled::Settled => println!("{subject} → {words}"),
                hatch_policy::Reconciled::AlreadySettled => {
                    println!("{subject} 此前已对账为{words}，未作改动")
                }
            }
        }
        ApprovalsCmd::History { limit } => {
            for a in q.list(None)?.into_iter().take(limit) {
                let when = a
                    .decided_at
                    .map(|t| fmt_local(&t, &app.tz))
                    .unwrap_or_else(|| "—".into());
                println!(
                    "{}  {:<9} {}  决定于 {when}  {}",
                    a.id,
                    a.status.as_str(),
                    a.title,
                    a.note
                );
            }
        }
    }
    Ok(())
}
