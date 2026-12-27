//! Built-in tools.

pub mod ask_user;
pub mod browser;
pub mod fs_read;
pub mod fs_write;
mod text_draft;
pub mod memory;
pub mod schedule;
pub mod shell;
pub mod skills;
pub mod web;

use crate::tool::{Registry, Tool};
use chrono::{NaiveDateTime, TimeZone};
use chrono_tz::Tz;
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use std::sync::Arc;

/// The tools every turn has. None reads or changes an outside account:
/// those come from the MCP servers the user enables.
pub fn default_registry() -> Registry {
    default_registry_with(vec![])
}

/// The default tools with `extra` ones listed after the memory tools.
pub fn default_registry_with(extra: Vec<Arc<dyn Tool>>) -> Registry {
    let base = Registry::new()
        .with(Arc::new(memory::MemorySearch))
        .with(Arc::new(memory::MemoryAdd))
        .with(Arc::new(memory::MemoryExplain));
    extra
        .into_iter()
        .fold(base, Registry::with)
        .with(Arc::new(schedule::ScheduleCreate))
        .with(Arc::new(schedule::ScheduleList))
        .with(Arc::new(schedule::ScheduleDelete))
        .with(Arc::new(ask_user::AskUser))
        .with(Arc::new(web::ApprovalStatusTool))
}

/// Options for the general-purpose tools.
#[derive(Clone, Debug)]
pub struct GeneralTools {
    /// File and shell tools are only offered when a workspace is configured.
    pub workspace: Option<crate::workspace::Workspace>,
    pub web_fetch: bool,
    /// Display name of the configured search backend, if any.
    pub search_backend: Option<String>,
    pub max_command_timeout_secs: u64,
}

/// Add file, shell and web tools to `reg` according to `opts`.
pub fn add_general_tools(mut reg: Registry, opts: &GeneralTools) -> Registry {
    if let Some(ws) = &opts.workspace {
        reg = reg
            .with(Arc::new(fs_read::FsRead { ws: ws.clone() }))
            .with(Arc::new(fs_read::FsList { ws: ws.clone() }))
            .with(Arc::new(fs_read::FsGlob { ws: ws.clone() }))
            .with(Arc::new(fs_read::FsGrep { ws: ws.clone() }))
            .with(Arc::new(fs_write::FsWrite { ws: ws.clone() }))
            .with(Arc::new(fs_write::FsEdit { ws: ws.clone() }))
            .with(Arc::new(text_draft::StageText { ws: ws.clone(), legacy_html: false }))
            .with(Arc::new(text_draft::PublishText { ws: ws.clone(), legacy_html: false }))
            .with(Arc::new(text_draft::StageText { ws: ws.clone(), legacy_html: true }))
            .with(Arc::new(text_draft::PublishText { ws: ws.clone(), legacy_html: true }))
            .with(Arc::new(shell::ShellRun { ws: ws.clone(), max_timeout_secs: opts.max_command_timeout_secs }));
    }
    if opts.web_fetch {
        reg = reg.with(Arc::new(web::WebFetch));
    }
    if let Some(name) = &opts.search_backend {
        reg = reg.with(Arc::new(web::WebSearch { backend_name: name.clone() }));
    }
    if reg.get("approval_status").is_none() {
        reg = reg.with(Arc::new(web::ApprovalStatusTool));
    }
    reg
}

/// Accept RFC3339 or local `YYYY-MM-DD HH:MM` / `YYYY-MM-DDTHH:MM`.
pub fn parse_user_time(s: &str, tz: &Tz) -> Result<Timestamp> {
    if let Ok(t) = parse_rfc3339(s) {
        return Ok(t);
    }
    for f in ["%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(s.trim(), f) {
            if let Some(t) = tz.from_local_datetime(&n).earliest() {
                return Ok(t.with_timezone(&chrono::Utc));
            }
        }
    }
    Err(Error::Invalid(format!("cannot parse time {s:?}; use RFC3339 or 'YYYY-MM-DD HH:MM'")))
}

#[cfg(test)]
#[path = "../../tests/unit/builtin/mod.rs"]
mod tests;
