//! Production entry point for the sub-agent child protocol.

use crate::app::App;
use crate::commands::chat::setup_turn;
use anyhow::{anyhow, Result};
use hatch_agent::subagent::{
    child::{filtered_tools, run, ChildEnv},
    ProcessTask,
};
use hatch_store::Db;
use std::sync::Arc;

/// The hidden subcommand name, checked before clap parsing.
pub const SUBCOMMAND: &str = "__subagent-run";

pub fn main() -> i32 {
    match run(prod_env) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("子代理启动失败：{e:#}");
            2
        }
    }
}

fn prod_env(task: &ProcessTask, db: Arc<Db>) -> Result<(App, ChildEnv)> {
    let home = task
        .home
        .clone()
        .ok_or_else(|| anyhow!("子代理任务缺少 home，无法读取配置"))?;
    let mut app = App::open_with_db(Some(&home), db)?;
    // No browser in a child process: sessions and Chromium profiles are
    // owned by the parent process (see BROWSER_TOOLS in hatch-agent).
    app.config.browser.enabled = false;
    // MCP tools only at the versions the parent offers (the scratch
    // database holds no trust records).
    app.mcp_trusted_versions = Some(task.tool_versions.clone());
    let router = app.router(app.default_limits())?;
    let setup = setup_turn(&app, task.workspace.as_deref())?;
    let (tools, unavailable) = filtered_tools(setup.tools, &task.tools);
    Ok((
        app,
        ChildEnv {
            router,
            tools,
            executors: setup.executors,
            gate: setup.gate,
            delegation: setup.delegation,
            skill_tools: setup.skill_tools,
            unavailable,
        },
    ))
}
