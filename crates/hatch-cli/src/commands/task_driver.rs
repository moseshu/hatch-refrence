//! Who drives a task's model steps, and whether it may start (T02).
//!
//! The driver is persisted with the run parameters, separately from
//! the execution mode (the *shape* of the run: fixed flow, ReAct,
//! plan …) and from the data source:
//!
//! * `live` — the server's configured models. The default for every
//!   new task.
//! * `scripted` — the offline stand-in over a fixture world. Only on
//!   explicit request, and only where a script exists.
//! * absent — a task stored before the driver was recorded. With a
//!   fixture world it keeps running offline, exactly as it was
//!   created; without one nobody can tell what was meant, so it
//!   waits for the user to confirm.
//!
//! [`preflight`] is the one gate every entry point passes (resident
//! worker, `task run`): a run that lacks a model, a tool or a confirmed
//! driver is held with a reason the user can act on. It never falls
//! back to a script or to made-up data.

use super::task_kinds::OFFICE_FLOWS;
use super::task_plan_runner::server_tools;
use super::task_run_params::RunParams;
use hatch_core::{Error, Result};
use hatch_plan::{PlanStore, StepStatus};
use hatch_store::Db;
use hatch_tasks::{BlockedKind, ExecStatus, Task, UnitStore};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Driver {
    Live,
    Scripted,
}

impl Driver {
    pub fn as_str(self) -> &'static str {
        match self {
            Driver::Live => "live",
            Driver::Scripted => "scripted",
        }
    }

    pub fn parse(s: &str) -> Result<Driver> {
        match s {
            "live" => Ok(Driver::Live),
            "scripted" => Ok(Driver::Scripted),
            other => Err(Error::Invalid(format!(
                "未知执行驱动 {other}（live/scripted）"
            ))),
        }
    }

    /// Whether this driver can run a task of this shape. The script
    /// answers from a fixture world, so it must never be paired with
    /// a real account, and ReAct has no script at all.
    pub fn check(self, kind: &str, source: &str, has_world: bool) -> Result<()> {
        if self == Driver::Live {
            return Ok(());
        }
        if source != "fixture" || !has_world {
            return Err(Error::Invalid(
                "scripted 驱动只能用于带 world 的 fixture 任务".into(),
            ));
        }
        if kind == "react" {
            return Err(Error::Invalid(
                "react 任务没有离线脚本，请用 live 驱动".into(),
            ));
        }
        Ok(())
    }
}

/// What this run has to work with.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Supplies<'a> {
    /// A real model router was built for this run.
    pub router: bool,
    /// Why the configured models could not be used, if they were tried.
    pub router_error: Option<&'a str>,
    /// A fixture world backs this run.
    pub fixture_world: bool,
}

/// Why a task may not start yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hold {
    pub kind: BlockedKind,
    pub reason: String,
}

/// Whether the task still has a step that calls a model. A task whose
/// model steps are already done (it only waits to write its file)
/// must not be held for a model it will not use.
pub(crate) fn needs_model(db: &Db, task: &Task) -> Result<bool> {
    let model_step = match task.kind.as_str() {
        "meeting-brief" | "react" => "gather",
        "weekly-report" => "triage",
        // Plan steps are tool calls; the model grades the contract's
        // natural-language items at the end.
        "plan" if !task.plan_id.is_empty() => {
            return Ok(PlanStore::new(db)
                .get(&task.plan_id)?
                .is_some_and(|p| p.acceptance.iter().any(|i| !i.is_predicate())));
        }
        _ => return Ok(false),
    };
    Ok(!step_done(db, &task.id, model_step)?)
}

fn step_done(db: &Db, task_id: &str, step: &str) -> Result<bool> {
    Ok(UnitStore::new(db)
        .get_step(task_id, step)?
        .is_some_and(|s| s.status == ExecStatus::Done))
}

/// Why the task cannot go on with the tools hatch has, or `None`. An
/// earlier version read mail and calendars itself; a task that still has to
/// is stopped before it does anything, with what it has done kept. One that
/// has only its result left to write goes on.
fn lacks_tools(db: &Db, task: &Task) -> Result<Option<Hold>> {
    const KEPT: &str = "已完成的步骤和结果都保留";
    let built_in = OFFICE_FLOWS.contains(&task.kind.as_str())
        || (task.source == "gmail" && task.kind != "delegate-join");
    if built_in {
        if step_done(db, &task.id, "gather")? {
            return Ok(None);
        }
        return Ok(Some(Hold {
            kind: BlockedKind::MissingInfo,
            reason: format!(
                "这个任务要读取的账户以前由 hatch 直接访问，现在改由 MCP 连接器提供，任务无法按原来的方式继续。{KEPT}；请取消它，启用对应的连接器后在对话里重新提出"
            ),
        }));
    }
    if task.kind != "plan" || task.plan_id.is_empty() {
        return Ok(None);
    }
    let Some(plan) = PlanStore::new(db).get(&task.plan_id)? else {
        return Ok(None);
    };
    let tools = server_tools();
    let missing = plan
        .steps
        .iter()
        .find(|s| s.status != StepStatus::Done && tools.get(&s.tool).is_none());
    Ok(missing.map(|s| Hold {
        kind: BlockedKind::Connection,
        reason: format!(
            "步骤 {}《{}》需要工具 {}，后台任务目前没有这个工具。{KEPT}；有了这个工具后任务会自动继续，不再需要请取消",
            s.id, s.title, s.tool
        ),
    }))
}

/// The gate: `None` = the task may run with these supplies.
pub(crate) fn preflight(
    db: &Db,
    task: &Task,
    params: Option<&RunParams>,
    have: Supplies<'_>,
) -> Result<Option<Hold>> {
    if !have.fixture_world {
        if let Some(hold) = lacks_tools(db, task)? {
            return Ok(Some(hold));
        }
    }
    if have.router || !needs_model(db, task)? {
        return Ok(None);
    }
    // A chat task goes on by itself; its user has no command to run.
    let from_chat = params.is_some_and(|p| p.world.is_none());
    let no_model = || Hold {
        kind: BlockedKind::Model,
        reason: match have.router_error {
            Some(e) => format!(
                "模型配置有误，无法使用：{}。请修正 config.toml（或 HATCH_LLM_*）后重启服务，任务会自动继续",
                hatch_core::secrets::redact(e)
            ),
            None => format!(
                "没有可用模型：请在 config.toml 配置 [[models]]（或设置 HATCH_LLM_*）后重启服务，任务会自动继续{}",
                if from_chat { "" } else { "；手动运行请加 --live" }
            ),
        },
    };
    let react = task.kind == "react";
    Ok(match params {
        // A CLI task: the command line is the explicit choice, and
        // without `--live` it means the script.
        None if react => Some(no_model()),
        None => None,
        Some(p) => match p.driver {
            Some(Driver::Live) => Some(no_model()),
            Some(Driver::Scripted) if !react => None,
            None if have.fixture_world && !react => None,
            _ => Some(Hold {
                kind: BlockedKind::Confirm,
                reason: format!(
                    "任务没有记录可用的执行驱动（升级前创建）：确认用真实模型执行请运行 `hatch task resume {} --driver live`，不再需要请取消",
                    task.id
                ),
            }),
        },
    })
}

/// Whether an approval bound to this task belongs to an offline
/// fixture run, whose side effects must never leave the machine. A
/// chat task without a world is filed under the `fixture` source too,
/// but it is a real request and keeps the configured sender.
pub(crate) fn is_fixture_run(db: &Db, task: &Task) -> Result<bool> {
    if task.source != "fixture" {
        return Ok(false);
    }
    Ok(RunParams::load(db, &task.id)?.is_none_or(|p| p.world.is_some()))
}
