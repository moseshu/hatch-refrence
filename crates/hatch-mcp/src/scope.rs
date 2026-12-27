//! Scopes for MCP clients: what a bearer token is allowed to do.
//!
//! A client token carries one or both of two scopes:
//!
//! * `read` — call read-only tools (`list_*`, `get_*`, `read_*`, ...),
//!   list tools/resources/prompts, read resources, poll approvals it
//!   queued itself. A read-only call never queues an approval, so a
//!   read-scope client never needs to poll one.
//! * `write` — everything `read` allows, plus state-changing tools
//!   (which still go through the gatekeeper/approval queue as usual).
//!
//! Which of our tools only read is decided by their action class
//! ([`is_read_class`]), never by their names.

/// One scope a client token may carry (shared with the product API's
/// per-client tokens; the definition lives in `hatch-core` so both
/// servers use the same one).
pub use hatch_core::client_tokens::Scope;

/// Whether an action class counts as "read" for scope purposes. The
/// line is state change, not the name: `ReadPersonal` (own data),
/// `FetchWeb` (remote reads — including read-only connector ops, which
/// are classed `FetchWeb`; egress itself is still governed by the
/// gatekeeper's `FetchWeb` policy), and `BrowseLocal` (look at a page
/// without submitting anything). Everything else mutates state, sends
/// something out, or submits to a site, and needs the `write` scope.
pub fn is_read_class(class: hatch_policy::ActionClass) -> bool {
    use hatch_policy::ActionClass::*;
    matches!(class, ReadPersonal | FetchWeb | BrowseLocal)
}

#[cfg(test)]
#[path = "../tests/unit/scope.rs"]
mod tests;
