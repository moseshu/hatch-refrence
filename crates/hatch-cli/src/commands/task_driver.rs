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
//! worker, `task run`): a run that lacks a model, a mail source or a
//! confirmed driver is held with a reason the user can act on. It
//! never falls back to a script or to an empty mailbox.

use super::task_run_params::RunParams;
use hatch_core::{Error, Result};
use hatch_plan::PlanStore;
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
    /// The mail comes from a real account.
    pub real_mail: bool,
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

/// Whether the task still has to read mail from its source.
fn needs_mail(db: &Db, task: &Task) -> Result<bool> {
    match task.kind.as_str() {
        "meeting-brief" | "weekly-report" => Ok(!step_done(db, &task.id, "gather")?),
        "meeting-invite" => Ok(true),
        _ => Ok(false),
    }
}

/// The gate: `None` = the task may run with these supplies.
pub(crate) fn preflight(
    db: &Db,
    task: &Task,
    params: Option<&RunParams>,
    have: Supplies<'_>,
) -> Result<Option<Hold>> {
    if !have.fixture_world && !have.real_mail && needs_mail(db, task)? {
        return Ok(Some(Hold {
            kind: BlockedKind::MissingInfo,
            reason: format!(
                "任务 kind {} 需要邮件来源，但没有指定：请取消后带数据源重新提交，或用 `hatch task run --task {}` 指定来源",
                task.kind, task.id
            ),
        }));
    }
    if have.router || !needs_model(db, task)? {
        return Ok(None);
    }
    // `task run` needs a mail source, and naming a fixture world would
    // turn a chat task into a run whose mail is never sent: do not send
    // its user there.
    let from_chat = params.is_some_and(|p| p.source != "gmail" && p.world.is_none());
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
