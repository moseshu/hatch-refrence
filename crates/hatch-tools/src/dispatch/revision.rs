//! T09: view, revise and cancel a proposal in the scope of the running call.
//!
//! [`view_proposal`] and [`cancel_pending`] take the caller's origin and
//! turn from the [`ToolContext`], never from arguments, and leave the rest
//! to the queue (see `hatch_policy::proposals`). The rest of this module is
//! about revising.
//!
//! [`revise_pending`] is the runtime's entry to [`ApprovalQueue::revise`]. The new version is
//! built exactly as dispatch builds any proposal: the real tool resolves
//! the complete new arguments into its payload, the call's class is
//! rechecked, the policy judges it, and the idempotency key is resolved
//! on the same chain an ordinary call with those arguments would use, so
//! repeating the revised action later finds the revised version instead
//! of queueing a duplicate.
//!
//! The new proposal must act on the same target as the revised one, as
//! the executor of that kind identifies it ([`crate::executors::ActionExecutor::correction_target`],
//! the identity explicit corrections are checked against): one kind and
//! class can still be another connector operation, another account or
//! another calendar. An executor that cannot identify its target cannot
//! have its proposals revised: the revision is refused as not revisable,
//! naming that reason, and the proposal can still be viewed and cancelled.
//!
//! Differences from dispatch, all on the safe side: nothing runs (a
//! revision is always queued for the user, whatever grants or autonomy
//! would let a fresh proposal run), a correction or an operation marker
//! cannot ride along, and the trusted scope (origin, turn) is taken from
//! the [`ToolContext`], never from the arguments.
//!
//! A model reaches these only through [`super::control`].

use super::{
    apply_floor, enforce_block, resolve_idempotency_key, review_intent, unknown_recipients,
    SubmissionCheck,
};
use crate::write_gate;
use crate::executors::ExecutorRegistry;
use crate::intent::IntentGateMode;
use crate::tool::{Registry, ToolContext};
use hatch_core::Result;
use hatch_llm::ToolCall;
use hatch_policy::{
    recheck_class, ActionRequest, ApprovalQueue, Cancelled, Decision, Gatekeeper, ProposalView,
    Revised, RevisionRefusal, RevisionRequest,
};
use serde_json::Value;

/// One revision, as the trusted runtime asks for it.
#[derive(Clone, Debug)]
pub struct RevisionCall<'a> {
    /// The exact version being revised.
    pub approval_id: &'a str,
    /// The version the caller saw.
    pub expected_version: i64,
    /// Durable identity of this request: a retry returns what it created.
    pub request_id: &'a str,
    /// The tool that proposes the action, and its complete new arguments.
    pub tool: &'a str,
    pub arguments: &'a Value,
}

/// The reason a revised proposal waits for the user when the policy alone
/// would not have asked.
pub const REVISION_REASON: &str = "这是对待审提议的修订，需要重新确认";

/// Proposal `approval_id` with every version of its operation, as the
/// caller may see it: `None` when it is not one of `ctx`'s own.
pub fn view_proposal(ctx: &ToolContext, approval_id: &str) -> Result<Option<ProposalView>> {
    ApprovalQueue::new(ctx.db).view_proposal(approval_id, &ctx.origin, &ctx.now)
}

/// Withdraw pending proposal `approval_id`, seen as `expected_version`, in
/// the scope of `ctx`. Runs nothing and undoes nothing.
pub fn cancel_pending(ctx: &ToolContext, approval_id: &str, expected_version: i64) -> Result<Cancelled> {
    ApprovalQueue::new(ctx.db).cancel_proposal(
        approval_id,
        expected_version,
        &ctx.origin,
        &ctx.turn_id,
        &ctx.now,
    )
}

fn refuse(why: RevisionRefusal) -> Result<Revised> {
    Ok(Revised::Refused(why))
}

/// Replace pending approval `call.approval_id` with the proposal `call.tool`
/// makes of `call.arguments`, in the scope of `ctx`.
pub fn revise_pending(
    reg: &Registry,
    executors: &ExecutorRegistry,
    gate: &Gatekeeper,
    ctx: &ToolContext,
    call: &RevisionCall,
) -> Result<Revised> {
    if crate::operation::split_marker(call.arguments).is_some() {
        return refuse(RevisionRefusal::NotRevisable(
            "a revision cannot also declare a separate operation".into(),
        ));
    }
    let Some(tool) = reg.get(call.tool) else {
        return refuse(RevisionRefusal::NotRevisable(format!("unknown tool `{}`", call.tool)));
    };
    // A malformed revision must never take a valid proposal's place.
    // An argument schema this check cannot fully read cannot vouch for
    // them either: such a tool's proposals are not revised.
    match crate::args_schema::check(&tool.spec().parameters, call.arguments) {
        Ok(()) => {}
        Err(crate::args_schema::SchemaError::Invalid(why)) => {
            return refuse(RevisionRefusal::InvalidArguments(why))
        }
        Err(crate::args_schema::SchemaError::Unreadable(why)) => {
            return refuse(RevisionRefusal::NotRevisable(format!(
                "the input schema of `{}` cannot be checked: {why}",
                call.tool
            )))
        }
    }
    let plan = tool.plan(call.arguments, ctx)?;
    let class = recheck_class(call.tool, plan.class.unwrap_or_else(|| tool.class()));
    let req = ActionRequest {
        class: Some(class),
        summary: plan.summary.clone(),
        unknown_recipients: unknown_recipients(ctx.db, &plan.recipients, &ctx.user_email)
            .unwrap_or_default(),
        recipients: plan.recipients.clone(),
        labels: plan.labels.clone(),
        tainted: ctx.tainted,
        versions: [(tool.subject(), tool.version())].into(),
    };
    let Some(mut proposal) = tool.to_approval(call.arguments, ctx)? else {
        return refuse(RevisionRefusal::NotRevisable(format!(
            "`{}` runs without an approval, so it has no proposal to revise",
            call.tool
        )));
    };
    if proposal.payload.get(crate::verification::PAYLOAD_CORRECTS_KEY).is_some() {
        return refuse(RevisionRefusal::NotRevisable(
            "a revision of a pending proposal cannot also correct an executed one".into(),
        ));
    }
    // Which target the new proposal acts on is only known to its executor.
    // Without that, no old proposal can be shown to be the same operation.
    let exec = executors.get(&proposal.kind);
    if exec.as_ref().and_then(|e| e.correction_target(&proposal.payload)).is_none() {
        return refuse(RevisionRefusal::NotRevisable(format!(
            "the executor of `{}` cannot identify what a proposal acts on",
            proposal.kind
        )));
    }
    proposal.origin.clone_from(&ctx.origin);
    proposal.turn_id.clone_from(&ctx.turn_id);
    // The intent gate judges a revision as it judges the proposal it
    // replaces: being asked for as a change is no way around it.
    let reviewed = ToolCall {
        id: ctx.call_id.clone(),
        name: call.tool.to_string(),
        arguments: call.arguments.clone(),
    };
    let verdict = review_intent(ctx, gate, &reviewed, &plan, class, &req, Some(&proposal));
    if ctx.intent_review.as_ref().is_some_and(|r| r.mode == IntentGateMode::Enforce) {
        if let Some(blocked) = verdict.as_ref().and_then(enforce_block) {
            let why = blocked.content.trim_start_matches("ERROR: ").to_string();
            return refuse(RevisionRefusal::Denied(why));
        }
    }
    // No grant applies: a revision never runs unasked.
    proposal.reasons = match apply_floor(class, &req, gate.evaluate(&req, &[], &ctx.now)) {
        Decision::Deny { reason } => return refuse(RevisionRefusal::Denied(reason)),
        Decision::RequireApproval { mut reasons } => {
            reasons.push(REVISION_REASON.into());
            reasons
        }
        Decision::Allow { .. } => vec![REVISION_REASON.into()],
    };
    proposal.preview = format!("{}\n（修订自审批 {}，旧版本作废）", proposal.preview, call.approval_id);
    let q = ApprovalQueue::new(ctx.db);
    let same_target = |old: &hatch_policy::Approval, new: &hatch_policy::NewApproval| {
        exec.as_ref().is_some_and(|exec| {
            matches!(
                (exec.correction_target(&old.payload), exec.correction_target(&new.payload)),
                (Some(a), Some(b)) if a == b
            )
        })
    };
    if crate::dispatch_facts::writes(class) && !crate::dispatch_facts::writes(proposal.class) {
        proposal.class = class;
    }
    // The new version may repeat another write where the old one did not.
    let outlook = write_gate::Outlook::of(ctx.db, executors, &proposal)?;
    let check = SubmissionCheck::new(&req, &proposal)?;
    check.write(ctx.db, || {
        ctx.db.transaction(|_| {
            let mut proposal = proposal.clone();
            let action_key = proposal.idempotency_key.clone();
            proposal.idempotency_key =
                resolve_idempotency_key(ctx.db, &q, &proposal.idempotency_key, &ctx.origin, None)?;
            let revised = q.revise(
                &RevisionRequest {
                    approval_id: call.approval_id.to_string(),
                    expected_version: call.expected_version,
                    request_id: call.request_id.to_string(),
                    origin: ctx.origin.clone(),
                    turn_id: ctx.turn_id.clone(),
                    action_key,
                    proposal,
                },
                &ctx.now,
                &same_target,
            )?;
            if let Revised::Created { id, .. } = &revised {
                outlook.record(&q, id, &ctx.now)?;
            }
            Ok(revised)
        })
    })
}
