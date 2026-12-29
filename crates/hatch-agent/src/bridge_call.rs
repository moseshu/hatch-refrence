//! Routing for the bridge's meta tools, called from the turn loop.
//!
//! `find_tool` searches the hidden tools (rebuilt from the live allowlist,
//! so a skill loaded mid-turn is searchable at once). `use_tool` refuses
//! listed tools ("call it directly"), re-checks the skill allowlist on the
//! routed tool, then dispatches through the same path as a direct call —
//! gate, safety floor and executors all apply, so a bridged call can never
//! be more permissive than the same call made directly.

use crate::bridge::{
    allowed_specs, is_meta_call, render_find_result_with_more, ToolBridge, FIND_USAGE, USE_TOOL,
};
use crate::resolved_call::{Entry, ResolvedCall};
use crate::subagent;
use hatch_core::{Result, Trust};
use hatch_llm::ToolCall;
use hatch_policy::Gatekeeper;
use hatch_tools::{
    dispatch_operation, BeforeRun, DispatchFacts, ExecutorRegistry, ImageAttachment,
    Registry, ToolContext,
};
use serde_json::Value;

/// Whether `name` is blocked by the skill allowlist. Meta tools
/// (list/load skills, find/use tool, proposal control) are exempt — they are
/// always offered; the allowlist is enforced on the tool a meta call routes to
/// instead (see [`blocked_revision`]).
/// Cancelling, pausing and resuming are part of managing delegations:
/// an allowlist that names a delegate tool also permits them.
pub(crate) fn allowlist_blocks(allowlist: &Option<Vec<String>>, name: &str) -> bool {
    let Some(a) = allowlist else {
        return false;
    };
    name != "list_skills"
        && name != "load_skill"
        && !crate::todo::is_todo_call(name)
        && !is_meta_call(name)
        && !hatch_tools::control::is_control_call(name)
        && !a.iter().any(|n| n == name)
        && !(subagent::is_cancel_call(name) && a.iter().any(|n| subagent::is_delegate_call(n)))
        && !(subagent::is_pause_call(name) && a.iter().any(|n| subagent::is_delegate_call(n)))
        && !(subagent::is_resume_call(name) && a.iter().any(|n| subagent::is_delegate_call(n)))
}

/// The tool a revision would propose with, when the skill allowlist blocks
/// it: revising a proposal is no way to a tool the skill does not allow.
pub(crate) fn blocked_revision(
    allowlist: &Option<Vec<String>>,
    resolved: &ResolvedCall<'_>,
) -> Option<String> {
    resolved.revises_with().filter(|tool| allowlist_blocks(allowlist, tool))
}

pub(crate) fn skill_refusal(allowlist: &Option<Vec<String>>, name: &str) -> String {
    let allowed = allowlist.as_ref().map(|a| a.join("、")).unwrap_or_default();
    format!("Skill restriction: the currently loaded skill allows only these tools: {allowed}. This call to {name} was refused.")
}

/// What one bridge call did: the parts the model sees, plus the
/// structured facts of what ran.
pub struct BridgeOutcome {
    pub content: String,
    pub trust: Trust,
    pub approvals: Vec<String>,
    /// The name the call is reported under: the routed tool when one
    /// ran, else the meta tool's own name.
    pub reported: String,
    /// The routed tool's image attachment, if any (e.g. a screenshot
    /// routed through `use_tool` still reaches the model).
    pub image: Option<ImageAttachment>,
    pub facts: DispatchFacts,
}

impl BridgeOutcome {
    fn control(content: String, reported: &str, facts: DispatchFacts) -> Self {
        BridgeOutcome {
            content,
            trust: Trust::System,
            approvals: Vec::new(),
            reported: reported.to_string(),
            image: None,
            facts,
        }
    }
}

/// Handle one `find_tool` / `use_tool` call.
///
/// Returns (content, trust, approval ids, reported name, image): a routed
/// call is reported under the tool it ran, as the bridge's caller would
/// name it; a refused call keeps the meta tool's own name. The image is
/// the routed tool's image attachment, if any.
pub fn bridge_call(
    tools: &Registry,
    executors: &ExecutorRegistry,
    gate: &Gatekeeper,
    call: &ToolCall,
    allowlist: &Option<Vec<String>>,
    ctx: &ToolContext,
) -> (String, Trust, Vec<String>, String, Option<ImageAttachment>) {
    let resolved = ResolvedCall::resolve(call);
    let o = bridge_call_with_facts(tools, executors, gate, &resolved, allowlist, ctx, &mut |_| {
        Ok(hatch_tools::RunBasis::default())
    });
    (o.content, o.trust, o.approvals, o.reported, o.image)
}

/// [`bridge_call`] on an already resolved call, with the facts of what
/// ran. A search is `Discovered`; a refusal or usage error ran nothing;
/// a routed call carries the facts its dispatch recorded. `before_run`
/// is passed to dispatch (see [`hatch_tools::dispatch_call_observed`]).
pub fn bridge_call_with_facts(
    tools: &Registry,
    executors: &ExecutorRegistry,
    gate: &Gatekeeper,
    resolved: &ResolvedCall<'_>,
    allowlist: &Option<Vec<String>>,
    ctx: &ToolContext,
    before_run: &mut dyn FnMut(BeforeRun) -> Result<hatch_tools::RunBasis>,
) -> BridgeOutcome {
    let bridge = ToolBridge::from_specs(allowed_specs(&tools.permitted(&gate.config), allowlist));
    let call = resolved.outer();
    let own = call.name.as_str();
    let invalid = || DispatchFacts::not_executed(None, Some("invalid".into()));
    if resolved.entry() == Entry::Discovery {
        let q = call
            .arguments
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if q.is_empty() {
            return BridgeOutcome::control(FIND_USAGE.into(), own, invalid());
        }
        if bridge.is_listed(q) {
            return BridgeOutcome::control(
                format!("{q} is in the tool list; call it directly."),
                own,
                DispatchFacts::discovered(),
            );
        }
        let (matches, more) = bridge.find_with_more(q);
        let hidden_names: Vec<&str> = bridge.hidden().iter().map(|s| s.name.as_str()).collect();
        return BridgeOutcome::control(
            render_find_result_with_more(&matches, &more, &hidden_names),
            own,
            DispatchFacts::discovered(),
        );
    }
    if let Some(usage) = resolved.usage_error() {
        return BridgeOutcome::control(usage.to_string(), own, invalid());
    }
    let inner = resolved.call();
    let name = inner.name.as_str();
    if bridge.is_listed(name)
        || subagent::is_delegate_call(name)
        || subagent::is_cancel_call(name)
        || subagent::is_pause_call(name)
        || subagent::is_resume_call(name)
    {
        return BridgeOutcome::control(
            format!(
                "{name} is in the tool list; call it directly, not through {USE_TOOL}. Nothing was executed this time."
            ),
            own,
            invalid(),
        );
    }
    if allowlist_blocks(allowlist, name) {
        return BridgeOutcome::control(
            skill_refusal(allowlist, name),
            own,
            DispatchFacts::not_executed(None, Some("denied".into())),
        );
    }
    if let Some(tool) = blocked_revision(allowlist, resolved) {
        return BridgeOutcome::control(
            skill_refusal(allowlist, &tool),
            own,
            DispatchFacts::not_executed(None, Some("denied".into())),
        );
    }
    // The inner call carries no operation marker (see `ResolvedCall`);
    // what one declared reaches dispatch on its own.
    let (out, facts) = dispatch_operation(
        tools,
        executors,
        gate,
        inner,
        ctx,
        before_run,
        resolved.separate_from(),
    );
    // A name outside the profile is refused by dispatch as unknown,
    // exactly as a direct call would be — and it keeps use_tool's own
    // name, since nothing ran under it.
    let known = tools.get(name).is_some() || hatch_tools::control::is_control_call(name);
    let reported = if known { name } else { own };
    BridgeOutcome {
        content: out.content,
        trust: out.trust,
        approvals: out.approval_id.into_iter().collect(),
        reported: reported.to_string(),
        image: out.image,
        facts,
    }
}
