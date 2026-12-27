//! The task kind registry (M1, task 4): a task's kind is data, not a
//! forked worker. A new kind adds one row here and one runner
//! function; the claim/lease/event/budget machinery stays shared
//! across kinds.

/// The kind a task gets when none is given: the agent works on what was asked
/// with the tools it has. It needs no mail, calendar or other account.
pub const DEFAULT_KIND: &str = "react";

/// Flows with fixed steps over the mail and calendar of a fixture world, for
/// evaluation. They run on nothing else.
pub const OFFICE_FLOWS: &[&str] = &["meeting-brief", "meeting-invite", "weekly-report"];

/// Every kind the worker can dispatch on.
pub const KNOWN_KINDS: &[&str] = &[
    "meeting-brief",
    "meeting-invite",
    "delegate-join",
    "weekly-report",
    // P1 generic orchestration: a bounded ReAct step and a
    // Plan-and-Execute plan, both submitted as durable goals.
    "react",
    "plan",
];

pub fn is_known_kind(kind: &str) -> bool {
    KNOWN_KINDS.contains(&kind)
}
