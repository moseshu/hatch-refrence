//! Facts a brief may mention — gathered by code from the user's own data.
//!
//! The model never adds information: it only orders and phrases these facts,
//! and every item it writes must cite them by id (see `compose`).
//!
//! Built in are the assistant's own records: approvals waiting and reminders.
//! Anything else comes from a [`FactSource`] the host hands in.

use chrono_tz::Tz;
use hatch_core::time::Timestamp;
use hatch_core::Result;
use hatch_policy::{ApprovalQueue, ApprovalStatus, AttentionPolicy, Notifier};
use hatch_store::Db;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fact {
    /// `F1`, `F2`, … — what the model cites.
    pub id: String,
    /// What it is about, for programs: `approval`, `reminder`, or what a
    /// source calls its facts.
    pub kind: String,
    /// The same for people.
    #[serde(default)]
    pub label: String,
    pub text: String,
    /// Where it came from: `approval:<id>`, `notification:<id>`, ….
    pub source: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Gathered {
    pub facts: Vec<Fact>,
    /// Coverage gaps, stated by code (never by the model).
    pub gaps: Vec<String>,
}

impl Gathered {
    pub fn push(&mut self, kind: &str, label: &str, text: String, source: String) {
        let id = format!("F{}", self.facts.len() + 1);
        self.facts.push(Fact { id, kind: kind.into(), label: label.into(), text, source });
    }
}

/// Facts from outside the assistant's own records. A source states what it
/// could not cover as a gap.
pub trait FactSource: Send + Sync {
    fn gather(&self, db: &Db, now: &Timestamp, tz: &Tz, out: &mut Gathered) -> Result<()>;
}

/// The sources a worker reads, in order.
pub type FactSources = Vec<Arc<dyn FactSource>>;

const MAX_REMINDERS: usize = 10;

/// Gather the facts of `sources`, then the assistant's own.
pub fn gather(db: &Db, now: &Timestamp, tz: &Tz, sources: &FactSources) -> Result<Gathered> {
    let mut g = Gathered::default();
    for source in sources {
        source.gather(db, now, tz, &mut g)?;
    }
    if sources.is_empty() {
        g.gaps.push("外部账户：这里只有待审批事项和提醒，没有读取 MCP 连接器里的内容（如邮件、日历）".into());
    }

    for a in ApprovalQueue::new(db).list(Some(ApprovalStatus::Pending))? {
        g.push("approval", "待审批", format!("{}（{}，`hatch approvals show {}`）", a.title, a.class.as_str(), a.id), format!("approval:{}", a.id));
    }

    let reminders = Notifier::new(db, AttentionPolicy { tz: *tz, ..Default::default() }).pending(false)?;
    for n in reminders.into_iter().filter(|n| !n.ref_id.starts_with("brief:") && !n.ref_id.starts_with("worker:")).take(MAX_REMINDERS) {
        g.push("reminder", "提醒", n.text.clone(), format!("notification:{}", n.id));
    }
    Ok(g)
}
