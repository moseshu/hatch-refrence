//! What a task that reports may put before the user besides its report.
//!
//! A brief reads mail and calendars. What it reads may ask for a reply or a
//! meeting; that is the sender's wish, not the user's. So its turn is given
//! reading tools only, and a kind of proposal is added when whoever created
//! the task asked for it. That is settled with the run parameters, before any
//! mail is read, and is the same for the first run and every resume.

use super::task_run_params::RunParams;
use hatch_core::{Error, Result};
use hatch_store::Db;
use hatch_tools::Registry;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Proposal {
    Email,
    Event,
}

impl Proposal {
    fn tool(self) -> &'static str {
        match self {
            Proposal::Email => "propose_email",
            Proposal::Event => "propose_event",
        }
    }
}

/// Reading, and asking the user. Nothing here changes or proposes anything.
const REPORT_TOOLS: &[&str] = &[
    "memory_search",
    "memory_explain",
    "calendar_list",
    "calendar_free_slots",
    "mail_search",
    "approval_status",
    "ask_user",
];

/// Parse `may_propose` of a create body.
pub(crate) fn parse(body: &Value) -> Result<BTreeSet<Proposal>> {
    match body.get("may_propose") {
        None | Some(Value::Null) => Ok(BTreeSet::new()),
        Some(v) => serde_json::from_value(v.clone())
            .map_err(|_| Error::Invalid("may_propose 须为 email / event 的数组".into())),
    }
}

/// The tools a report turn of this task runs and resumes with. A task that
/// recorded no permission only reads.
pub(crate) fn report_tools(db: &Db, task_id: &str, all: &Registry) -> Result<Registry> {
    let may = RunParams::load(db, task_id)?.map(|p| p.may_propose).unwrap_or_default();
    let names: Vec<&str> =
        REPORT_TOOLS.iter().copied().chain(may.into_iter().map(Proposal::tool)).collect();
    Ok(all.filtered(&names))
}
