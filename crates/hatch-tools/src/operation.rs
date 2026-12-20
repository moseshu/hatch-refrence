//! Which logical operation a state-changing call belongs to.
//!
//! The same action proposed again by one origin can be three different
//! things: the same operation retried, an explicit revision of an earlier
//! one (`corrects_approval`, a superseding proposal), or a new operation
//! that happens to carry the same arguments ("reserve another 200"). The
//! origin, the arguments and the payload digest cannot tell these apart.
//!
//! Dispatch therefore decides only what the call's own identity shows — the
//! same plan step, or the same turn of the same origin — and refuses to
//! guess the rest: it neither reuses the other operation's approval nor
//! writes again, and tells the model which approval holds that action. A
//! model whose user asked for another, separate action says so explicitly
//! by naming that approval in [`SEPARATE_FROM_ARG`]; dispatch then gives the
//! call an approval of its own.
//!
//! A declaration is only the model's word, so it never authorizes an effect
//! by itself: it is refused while any attempt at the same action has an
//! outcome nobody knows yet, and an accepted one always waits for the
//! user's approval (never a grant or the class's autonomy). The marker is
//! always taken off the arguments; honouring it is a model-visible
//! protocol that stays off until it has been validated with real models
//! ([`separate_operations_enabled`]).

use serde_json::Value;

/// Reserved argument a model adds to a call to declare it a new operation
/// alongside an existing approval of the same action, by that approval's
/// id. It belongs to the runtime: dispatch removes it before the tool plans
/// or sees the call, and plan matching ignores it.
pub const SEPARATE_FROM_ARG: &str = "_separate_from";

/// Environment switch for the separate-operation protocol.
pub const SEPARATE_OPERATIONS_ENV: &str = "HATCH_SEPARATE_OPERATIONS";

/// Whether dispatch honours [`SEPARATE_FROM_ARG`] and tells the model about
/// it. Off unless `HATCH_SEPARATE_OPERATIONS` is `1`, `on` or `true`: when
/// off the marker is still removed, and ignored.
pub fn separate_operations_enabled() -> bool {
    std::env::var(SEPARATE_OPERATIONS_ENV).is_ok_and(|v| {
        matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true")
    })
}

/// `args` without the reserved marker, with the approval id it named
/// (`None` when it named none). `None` overall when the marker is absent.
pub fn split_marker(args: &Value) -> Option<(Value, Option<String>)> {
    let object = args.as_object()?;
    let raw = object.get(SEPARATE_FROM_ARG)?;
    let named = raw
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let mut clean = object.clone();
    clean.remove(SEPARATE_FROM_ARG);
    Some((Value::Object(clean), named))
}

/// `args` as the tool and the plan see them: without the reserved marker.
pub fn plain_arguments(args: &Value) -> Value {
    split_marker(args)
        .map(|(clean, _)| clean)
        .unwrap_or_else(|| args.clone())
}

#[cfg(test)]
#[path = "../tests/unit/operation.rs"]
mod tests;
