//! One model tool call, resolved to the call it actually runs.
//!
//! A model reaches a tool either directly or through the bridge's
//! `use_tool { name, arguments }` envelope. Everything that reasons about
//! what ran (duplicate detection, plan coverage, error streaks, effect
//! records, argument checks) must see the same tool and arguments either
//! way, while the reply still goes back under the outer call's id. The
//! envelope is parsed once, here, and every consumer reads from this.
//!
//! The runtime's operation marker (`hatch_tools::operation`) is taken off
//! here too, on either path: it is never part of the action. Every
//! consumer sees the arguments the tool will run with, so a marker —
//! valid, empty, malformed or naming nothing — cannot change what counts
//! as the same action. What it declared is kept apart
//! ([`ResolvedCall::separate_from`]) for dispatch alone to judge.

use crate::bridge::{parse_use_call, FIND_TOOL, USE_TOOL};
use hatch_llm::ToolCall;
use hatch_tools::operation::split_marker;
use serde_json::Value;

/// How the model reached the tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// Called by its own name.
    Direct,
    /// Routed through `use_tool`.
    Bridged,
    /// A `find_tool` search: it describes tools and runs none.
    Discovery,
}

#[derive(Clone, Debug)]
enum Route {
    /// Called by name; carries the call without the operation marker
    /// when the model added one.
    Direct(Option<ToolCall>),
    Discovery,
    Bridged(ToolCall),
    /// A `use_tool` call whose envelope could not be read; carries the
    /// usage text returned to the model.
    Malformed(String),
}

/// A model call and the call it resolves to.
#[derive(Clone, Debug)]
pub struct ResolvedCall<'a> {
    outer: &'a ToolCall,
    route: Route,
    separate_from: Option<String>,
}

/// `call` without the operation marker, and what the marker named.
fn unmarked(call: ToolCall) -> (ToolCall, Option<String>) {
    match split_marker(&call.arguments) {
        Some((arguments, named)) => (ToolCall { arguments, ..call }, named),
        None => (call, None),
    }
}

impl<'a> ResolvedCall<'a> {
    pub fn resolve(outer: &'a ToolCall) -> Self {
        let mut separate_from = None;
        let route = if outer.name == USE_TOOL {
            match parse_use_call(&outer.arguments) {
                Ok((name, arguments)) => {
                    let (inner, named) = unmarked(ToolCall {
                        id: outer.id.clone(),
                        name,
                        arguments,
                    });
                    separate_from = named;
                    Route::Bridged(inner)
                }
                Err(usage) => Route::Malformed(usage),
            }
        } else if outer.name == FIND_TOOL {
            Route::Discovery
        } else {
            match split_marker(&outer.arguments) {
                Some((arguments, named)) => {
                    separate_from = named;
                    Route::Direct(Some(ToolCall {
                        id: outer.id.clone(),
                        name: outer.name.clone(),
                        arguments,
                    }))
                }
                None => Route::Direct(None),
            }
        };
        ResolvedCall {
            outer,
            route,
            separate_from,
        }
    }

    /// The call as the model wrote it; its id answers the model.
    pub fn outer(&self) -> &'a ToolCall {
        self.outer
    }

    pub fn entry(&self) -> Entry {
        match self.route {
            Route::Direct(_) => Entry::Direct,
            Route::Discovery => Entry::Discovery,
            Route::Bridged(_) | Route::Malformed(_) => Entry::Bridged,
        }
    }

    /// The call that runs: the routed one for `use_tool`, otherwise the
    /// outer call itself (a malformed envelope runs nothing, and keeps
    /// the outer identity); never with the operation marker.
    pub fn call(&self) -> &ToolCall {
        match &self.route {
            Route::Bridged(inner) | Route::Direct(Some(inner)) => inner,
            _ => self.outer,
        }
    }

    pub fn name(&self) -> &str {
        &self.call().name
    }

    pub fn arguments(&self) -> &Value {
        &self.call().arguments
    }

    /// The approval a valid operation marker named (a non-empty text);
    /// `None` for no marker, or one that names nothing.
    pub fn separate_from(&self) -> Option<&str> {
        self.separate_from.as_deref()
    }

    /// The proposal this call would make when it is a control call revising
    /// one (see `hatch_tools::control`), as the direct call that proposes
    /// the same: a check of what is proposed applies to it, on either path.
    pub fn revision(&self) -> Option<ToolCall> {
        let (name, arguments) = hatch_tools::control::revised_call(self.name(), self.arguments())?;
        Some(ToolCall { id: self.outer.id.clone(), name, arguments })
    }

    /// The tool a revision proposes with: whatever limits which tools may
    /// be used applies to that one.
    pub fn revises_with(&self) -> Option<String> {
        self.revision().map(|c| c.name)
    }

    /// The usage text for a `use_tool` envelope that could not be read.
    pub fn usage_error(&self) -> Option<&str> {
        match &self.route {
            Route::Malformed(usage) => Some(usage.as_str()),
            _ => None,
        }
    }

    /// The arguments to record for a call reported under `reported`: the
    /// routed tool's own arguments when the report names it, else the
    /// outer call's (a refused `use_tool` is reported as itself), without
    /// the operation marker.
    pub fn arguments_for(&self, reported: &str) -> &Value {
        match &self.route {
            Route::Bridged(inner) if inner.name == reported => &inner.arguments,
            Route::Direct(Some(plain)) => &plain.arguments,
            _ => &self.outer.arguments,
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/resolved_call.rs"]
mod tests;
