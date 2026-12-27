//! Mail and calendar tools over a local database. They serve made-up worlds;
//! a real account is reached through the MCP servers of this crate.

pub mod actions;
pub mod calendar;
pub mod mail;
mod simulated;

pub use simulated::simulated_registry;

use hatch_tools::builtin::default_registry_with;
use hatch_tools::{Registry, Tool};
use std::sync::Arc;

/// The tools that read or change mail or a calendar, in listing order.
pub fn office_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(calendar::CalendarList),
        Arc::new(calendar::CalendarFreeSlots),
        Arc::new(mail::MailSearch),
        Arc::new(actions::ProposeEmail),
        Arc::new(actions::ProposeEvent),
    ]
}

/// The default tools plus mail and calendar: for an evaluation or a test
/// whose whole database is made up.
pub fn office_registry() -> Registry {
    default_registry_with(office_tools())
}
