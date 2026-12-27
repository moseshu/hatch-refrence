//! The tool registry every planner and turn loop sees.
//!
//! One construction, shared by the chat turn loop (`setup_turn`), the
//! product API, and the `hatch plan` commands — so the planner validates
//! a plan against exactly the registry the executor will run it with. A
//! step naming a tool this registry cannot resolve is a broken plan, so
//! the planner is given the FULL registry here, not the Tool Bridge's
//! hot set: the bridge only changes what the turn loop *lists* to the
//! model (`Agent::tool_specs`); the registry stays the authority, and
//! `parse_plan_json` validates against the same registry.
//!
//! Sources, in order: built-in general tools (memory / mail / calendar /
//! file / shell / web) → browser tools → MCP tools from connected servers
//! (`mcp_<server>_<tool>`) → connector tools (`connector_<name>_<op>`) →
//! artifact/widget tools → skill tools (`list_skills` / `load_skill`,
//! never filtered out). An active skill's `tools` allowlist narrows the
//! registry for the turn — and it also applies to MCP tools, which are
//! added before the filter. A failed MCP server or a bad connector
//! manifest only warns; the registry keeps the tools that did load.

use crate::app::App;
use anyhow::Result;
use hatch_skills::Skill;
use hatch_tools::builtin::browser::add_browser_tools;
use hatch_tools::builtin::skills::add_skill_tools;
use hatch_tools::builtin::{add_general_tools, GeneralTools};
use hatch_tools::{Registry, Workspace};
use std::path::Path;
use std::sync::Arc;

/// Everything a caller needs from the registry construction: the
/// registry itself, the resolved workspace (if any), the active skills'
/// tool allowlist (if any skill narrows the registry), and the active
/// skills (for their context bodies).
pub(crate) struct ToolSet {
    pub tools: Registry,
    pub workspace: Option<Workspace>,
    pub skill_tools: Option<Vec<String>>,
    pub active_skills: Vec<Skill>,
}

/// Build the full tool registry for this process (see the module docs).
pub(crate) fn tool_registry(app: &App, workspace: Option<&Path>) -> Result<ToolSet> {
    Ok(registry_over(app, app.general_tools(workspace)?))
}

/// The rest of the construction, once the workspace is known to be usable.
/// It cannot fail: what does not load is left out with a warning.
pub(crate) fn registry_over(app: &App, general: GeneralTools) -> ToolSet {
    let mut tools = add_general_tools(app.base_tools(), &general);
    if let Some(b) = app.browser() {
        tools = add_browser_tools(tools, b);
    }
    // MCP tools: connected once per process; a failed server only warns.
    // Added before the skill filter below so an active skill allowlist
    // also applies to them.
    let mcp = app.mcp();
    for w in &mcp.warnings {
        eprintln!("（{w}）");
    }
    // Only tools trusted at their current version; withheld ones were
    // reported in the warnings above.
    for t in mcp.registry_tools() {
        tools = tools.with(t);
    }
    // Connector tools: installed manifests under $HATCH_HOME/connectors.
    // A bad manifest only warns (see connector_tools); side-effecting ops
    // go through the approval queue like any other tool.
    for t in app.connector_tools() {
        tools = tools.with(t);
    }
    // Artifact/widget tools: show_options / create_artifact /
    // share_artifact.
    for t in hatch_artifacts::tools::artifact_tools_in_workspace(
        &app.artifacts_dir(),
        general.workspace.clone(),
    ) {
        tools = tools.with(t);
    }
    // P1 generic orchestration: the chat agent files durable goals
    // and reads their progress from the same ledger `task show`
    // serves. These are core product tools, so they survive a skill
    // allowlist like list_skills / load_skill do (see the filter
    // below) instead of vanishing when a skill narrows the tools.
    tools = tools.with(Arc::new(
        crate::commands::task_orchestration_tools::SubmitGoalTool,
    ));
    tools = tools.with(Arc::new(
        crate::commands::task_orchestration_tools::TaskStatusTool,
    ));
    // Skills: list/load tools, plus active skills as a context layer.
    // A skill's `tools` allowlist narrows the registry for this turn;
    // list_skills / load_skill are never filtered out.
    let skill_reg = Arc::new(app.skill_registry());
    tools = add_skill_tools(tools, skill_reg, &app.home);
    let active = app.active_skills();
    let mut skill_tools: Option<Vec<String>> = None;
    if !active.is_empty() {
        let mut allowed: Vec<String> = Vec::new();
        for s in &active {
            for t in &s.tools {
                if !allowed.contains(t) {
                    allowed.push(t.clone());
                }
            }
        }
        let names = active
            .iter()
            .map(|s| s.name.clone())
            .collect::<Vec<_>>()
            .join("、");
        if allowed.is_empty() {
            eprintln!("（已加载技能：{names}）");
        } else {
            skill_tools = Some(allowed.clone());
            let mut keep: Vec<&str> = allowed.iter().map(String::as_str).collect();
            // list_skills / load_skill are never filtered out — and
            // neither are the P1 orchestration tools: a skill that
            // narrows the tools must not take away filing a goal or
            // reading its progress.
            keep.extend(["list_skills", "load_skill", "submit_goal", "task_status"]);
            tools = tools.filtered(&keep);
            eprintln!(
                "（已加载技能：{names}；工具限定为：{}）",
                allowed.join("、")
            );
        }
    }
    ToolSet {
        workspace: general.workspace,
        tools,
        skill_tools,
        active_skills: active,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/commands/tools.rs"]
mod tests;
