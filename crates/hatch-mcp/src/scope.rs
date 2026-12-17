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
//! Which tools count as read-only is the same name heuristic the CLI
//! `hatch mcp call` command has always used (moved here so the server
//! enforces the same rule): `list`/`get`/`read`/`search`/`fetch`/
//! `echo`/`query` prefixes, or a name containing `list` / `read`.

/// One scope a client token may carry (shared with the product API's
/// per-client tokens; the definition lives in `hatch-core` so both
/// servers use the same one).
pub use hatch_core::client_tokens::Scope;

/// A tool name is treated as read-only when it only reads: list/get/
/// read/search/fetch/echo/query prefixes (or contains `list` / `read`).
/// Anything else is treated as possibly state-changing.
pub fn is_read_only_tool(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["list", "get", "read", "search", "fetch", "echo", "query"]
        .iter()
        .any(|p| n.starts_with(p))
        || n.contains("list")
        || n.contains("read")
}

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
