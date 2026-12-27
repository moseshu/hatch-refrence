//! `hatch-triage` — the first end-to-end scenario: mail + calendar triage.
//!
//! ```text
//! sync ─► classify (quarantined) ─► enrich (people/VIP, injection heuristics)
//!      ─► calendar (conflicts / free slots / propose event)
//!      ─► draft reply (recipient fixed by code) ─► gate ─► approval queue
//!      ─► notify (attention budget) ─► receipt
//! ```
//!
//! Every step is recorded in `workflow_steps`, so a re-run (or a run after a
//! crash) resumes where it stopped and never queues the same reply twice.
//!
//! This is an office workflow over a made-up world: evaluations and drills run
//! it. It reads no account of the user's; those are reached through MCP.
//! The scheduled office workers live here too: [`triage_sync`],
//! [`weekly_report`] and the mail and calendar facts of a brief
//! ([`brief_source`]).

pub mod boundary;
pub mod brief_source;
pub mod classify;
pub mod desensitize;
pub mod draft;
pub mod injection;
pub mod model;
pub mod receipt;
pub mod repo;
pub mod seed;
pub mod triage_sync;
pub mod weekly_report;
pub mod workflow;

pub use brief_source::OfficeFacts;
pub use model::{Category, ExtractedEvent, TriageResult};
pub use receipt::{ItemReceipt, Receipt};
pub use triage_sync::TriageSyncWorker;
pub use weekly_report::WeeklyReportWorker;
pub use workflow::{TriageConfig, TriageWorkflow};
