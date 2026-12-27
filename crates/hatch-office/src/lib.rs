//! `hatch-office` — mail and calendar, outside the assistant's core.
//!
//! * [`mcp`] — two MCP servers, `hatch-mail-mcp` and `hatch-calendar-mcp`.
//!   They are how the assistant reaches a real account: the user adds them to
//!   `[[mcp_servers]]`, and every call then goes through the approvals, grants
//!   and tool reviews that any third-party tool goes through.
//! * [`tools`], [`executors`], [`simulated`] — office tools over a local
//!   database, for made-up worlds: evaluations, drills and tests.
//!
//! No core crate depends on this one, and this one may depend only on the
//! core's tool interfaces.

pub mod executors;
pub mod google_event;
pub mod mcp;
mod readers;
pub mod simulated;
pub mod tools;

pub use executors::{CreateEventExecutor, EmailPayload, EventPayload, SendEmailExecutor};
pub use google_event::CreateGoogleEventExecutor;
pub use simulated::SimulatedExecutor;
pub use tools::{office_registry, office_tools, simulated_registry};
