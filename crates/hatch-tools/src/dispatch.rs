//! The single path from "the assistant wants to do X" to "X happened".
//!
//! ```text
//! tool call ─► plan ─► Gatekeeper ─┬─ Deny ───────────────► error back to the model
//!                                  ├─ RequireApproval ────► approval queue (pending) ─► user decides later
//!                                  └─ Allow ─┬─ read/memory tool ─► Tool::call
//!                                            └─ external effect ─► approval (auto-approved, audited) ─► executor
//! ```

use crate::dispatch_facts::{DispatchFacts, DispatchOutcome, FailureStage};
use crate::executors::{execute_approved_with, ExecOutcome, ExecutorRegistry};
use crate::intent::{
    action_digest, intent_digest, project_fields, rules_digest, run_judge, Counterfactual,
    IntentGateMode, IntentJudgeInput, IntentVerdictStore, PreparedActionView, VerdictRecord,
};
use crate::tool::{ImageAttachment, PlannedAction, Registry, ToolContext};
use crate::write_gate;
use hatch_core::ids::{conversation_origins, same_conversation};
use hatch_core::time::Timestamp;
use hatch_core::{CancelToken, Error, Result, Trust};
use hatch_llm::ToolCall;
use hatch_memory::People;
use hatch_policy::{
    floor_reading, recheck_class, ActionClass, ActionLedger, ActionRequest, ApprovalQueue,
    ApprovalStatus, Decision, FloorReading, Gatekeeper, GrantStore, NewApproval, SubmitOutcome,
    AUTO_REASON,
};
use hatch_store::Db;

#[derive(Clone, Debug, PartialEq)]
pub enum RouteOutcome {
    /// Waiting for the user. `existed` = this exact action was already queued.
    Queued {
        id: String,
        reasons: Vec<String>,
        existed: bool,
    },
    Executed {
        id: String,
        result: String,
    },
    /// Already handled in an earlier run (executed / rejected / expired).
    AlreadyHandled {
        id: String,
        status: ApprovalStatus,
    },
    Denied {
        reason: String,
    },
    Failed {
        id: String,
        error: String,
    },
}

/// The safety floor's verdict on a shell command, as an approval
/// reason. `None` means the command is clear: the gate's decision
/// stands. The reason names the rule, never the command itself — the
/// command may hold a credential.
fn floor_hold_reason(command: Option<&str>) -> Option<String> {
    let command = command?;
    let home = std::env::var("HOME").ok();
    match floor_reading(command, home.as_deref()) {
        FloorReading::Clear => None,
        FloorReading::Hit { rule, label } => Some(format!(
            "命中安全底线（{}）：{}，必须由你确认",
            rule.as_str(),
            label
        )),
        FloorReading::Unread => {
            Some("命中安全底线（unreadable）：命令无法可靠解析，必须由你确认".into())
        }
    }
}

/// Safety floor: a shell command on the never-list — or one the
/// lexer cannot read — goes to the approval queue even when a grant
/// would allow it. The floor overrides Allow before any grant is
/// consumed or anything executes; Deny still wins over the floor.
fn apply_floor(class: ActionClass, req: &ActionRequest, decision: Decision) -> Decision {
    if class != ActionClass::ExecCommand {
        return decision;
    }
    let Some(reason) = floor_hold_reason(req.recipients.first().map(|s| s.as_str())) else {
        return decision;
    };
    match decision {
        Decision::Allow { .. } => Decision::RequireApproval {
            reasons: vec![reason],
        },
        Decision::RequireApproval { mut reasons } => {
            reasons.insert(0, reason);
            Decision::RequireApproval { reasons }
        }
        Decision::Deny { .. } => decision,
    }
}

/// L0 intent gate: deterministic pre-judgment (read-only, floor
/// included) → judge → record. In Observe mode dispatch is never
/// affected — the caller proceeds on the original route, which
/// re-evaluates the gate at submit time, so grants that changed
/// while the judge ran still win; store-write failures are
/// swallowed for the same reason. Return the verdict for the caller's
/// enforcement policy. Skipped outcomes keep the original route.
#[allow(clippy::too_many_arguments)]
fn review_intent(
    ctx: &ToolContext,
    gate: &Gatekeeper,
    call: &ToolCall,
    plan: &PlannedAction,
    class: ActionClass,
    req: &ActionRequest,
    deferred: Option<&NewApproval>,
) -> Option<VerdictRecord> {
    let Some(review) = &ctx.intent_review else {
        return None;
    };
    if !crate::intent::in_scope(class) {
        return None;
    }
    let store = IntentVerdictStore::new(ctx.db);
    let (tool_label, payload) = match deferred {
        Some(a) => (a.kind.as_str(), &a.payload),
        None => (call.name.as_str(), &call.arguments),
    };
    let digest = action_digest(tool_label, class, payload);
    let mut record = VerdictRecord {
        turn_id: review.turn_id.clone(),
        origin: ctx.origin.clone(),
        action_digest: digest.clone(),
        tool: tool_label.to_string(),
        class: class.as_str().to_string(),
        target: plan.recipients.join(","),
        intent_digest: intent_digest(&review.intent),
        rules_digest: rules_digest(),
        tainted: ctx.tainted,
        judge_version: review.judge.version().to_string(),
        verdict: "skipped".into(),
        reason: String::new(),
        cache_hit: false,
        counterfactual: String::new(),
        failure_kind: String::new(),
        context_missing: review.context_missing,
        attempts: Vec::new(),
    };
    let save = |r: &VerdictRecord| {
        let _ = store.record(r, &ctx.now);
    };
    // Pre-judgment 1: idempotency. An existing approval (or an
    // already-handled one) keeps the original route; L0 only
    // records that it was skipped, and why.
    if let Some(a) = deferred {
        if let Ok(Some(existing)) = ApprovalQueue::new(ctx.db).by_key(&a.idempotency_key) {
            record.counterfactual = match existing.status {
                ApprovalStatus::Pending => Counterfactual::ExistingApproval,
                _ => Counterfactual::AlreadyHandled,
            }
            .as_str()
            .to_string();
            record.reason = "已有审批或已处理，沿用原路由".into();
            save(&record);
            return None;
        }
    }
    // Pre-judgment 2: the deterministic decision, floor included.
    // Read-only: grants with a version conflict are left for the real
    // route to invalidate; the gate itself ignores them.
    let grants = GrantStore::new(ctx.db)
        .active_for(class, &ctx.now)
        .unwrap_or_default();
    let decision = apply_floor(class, req, gate.evaluate(req, &grants, &ctx.now));
    let counterfactual = match (&decision, deferred) {
        (Decision::Deny { .. }, _) => {
            record.counterfactual = Counterfactual::WouldDeny.as_str().to_string();
            record.reason = "确定性策略拒绝，未送评委".into();
            save(&record);
            return None;
        }
        (Decision::RequireApproval { .. }, None) => {
            record.counterfactual = Counterfactual::DirectCantQueue.as_str().to_string();
            record.reason = "direct 路径需要审批但无法排队，未派发".into();
            save(&record);
            return None;
        }
        (Decision::RequireApproval { .. }, Some(_)) => Counterfactual::WouldQueue,
        (Decision::Allow { .. }, _) => Counterfactual::WouldAutoExecute,
    };
    record.counterfactual = counterfactual.as_str().to_string();
    // Cache: same action, same turn, same intent/taint/judge.
    // Records rebuilt without their persisted batch context never
    // reuse a verdict.
    if !review.context_missing {
        if let Ok(Some(cached)) = store.find_cached(
            &review.turn_id,
            &digest,
            &record.intent_digest,
            ctx.tainted,
            review.judge.version(),
        ).map(|cached| cached.filter(|cached| cached.counterfactual == record.counterfactual)) {
            record.verdict = cached.verdict;
            record.reason = cached.reason;
            record.failure_kind = cached.failure_kind;
            record.cache_hit = true;
            save(&record);
            return Some(record);
        }
    }
    let input = IntentJudgeInput {
        intent: review.intent.clone(),
        counterfactual: Some(counterfactual),
        action: PreparedActionView {
            tool: tool_label.to_string(),
            class,
            summary: plan.summary.clone(),
            recipients: plan.recipients.clone(),
            labels: plan.labels.iter().map(|l| format!("{l:?}")).collect(),
            fields: project_fields(payload),
        },
        tainted: ctx.tainted,
    };
    let (judgement, attempts) = run_judge(review.judge, &input, &ctx.cancel);
    record.attempts = attempts;
    record.verdict = judgement.verdict.as_str().to_string();
    record.reason = judgement.reason;
    record.failure_kind = judgement
        .failure
        .map(|f| f.as_str().to_string())
        .unwrap_or_default();
    save(&record);
    Some(record)
}

/// The Enforce disposition of a judged verdict: `None` lets the
/// original route proceed (Observe always, allow always); a deny
/// or uncertain verdict blocks dispatch and hands the model a
/// reason it can act on — fix the parameters, ask the user to
/// clarify, or retry when the judge is back.
fn enforce_block(record: &VerdictRecord) -> Option<DispatchResult> {
    match (record.verdict.as_str(), record.failure_kind.as_str()) {
        ("deny", _) => Some(err_kind(
            "intent_denied",
            format!(
                "意图门拦截：{}。该动作与用户意图不符，未执行。请修正参数后重试，或向用户汇报。",
                record.reason
            ),
        )),
        ("uncertain", "judge_unavailable") => Some(err_kind(
            "intent_unavailable",
            format!(
                "意图门拦截：评委暂时不可用（{}）。未执行，请稍后重试。",
                record.reason
            ),
        )),
        ("uncertain", _) => Some(err_kind(
            "intent_uncertain",
            format!(
                "意图门拦截：用户意图无法核对（{}）。未执行，请向用户澄清后再继续。",
                record.reason
            ),
        )),
        _ => None,
    }
}

fn auto_send_block(review: Option<&VerdictRecord>) -> Option<DispatchResult> {
    if let Some(review) =
        review.filter(|r| r.counterfactual == Counterfactual::WouldAutoExecute.as_str())
    {
        return enforce_block(review);
    }
    // A standing grant may be added while the reviewer evaluates a proposal.
    // A verdict about queueing cannot authorize an automatic send.
    Some(err_kind(
        "intent_unavailable",
        "意图门拦截：自动发送缺少对应评审，未执行。请重新评审后再试。".into(),
    ))
}

/// Route an external action through gate → queue → (maybe) executor.
pub fn route_action(
    db: &Db,
    gate: &Gatekeeper,
    executors: &ExecutorRegistry,
    req: &ActionRequest,
    approval: NewApproval,
    now: &Timestamp,
) -> Result<RouteOutcome> {
    route_action_with(db, gate, executors, req, approval, now, None)
}

/// [`route_action`] whose auto-executed actions honour `cancel`.
pub fn route_action_with(
    db: &Db,
    gate: &Gatekeeper,
    executors: &ExecutorRegistry,
    req: &ActionRequest,
    approval: NewApproval,
    now: &Timestamp,
    cancel: Option<&CancelToken>,
) -> Result<RouteOutcome> {
    route_action_after_review(db, gate, executors, req, approval, now, cancel, None, None)
        .map_err(|error| match error {
            RoutingError::Policy(error) => error,
            RoutingError::Intent(result) => Error::Denied(result.content),
            // No caller of this entry can declare a separate operation.
            RoutingError::Unclear(existing) => {
                let effect = hatch_policy::action_effect(db, &existing)
                    .unwrap_or(hatch_policy::ActionEffect::Uncertain);
                Error::Denied(unclear_operation(&existing, effect, false).content)
            }
            RoutingError::Revised(old, latest) => {
                Error::Denied(revised_operation(db, &old, &latest, false).content)
            }
            RoutingError::Uncorrectable(held, effect) => {
                Error::Denied(uncorrectable_operation(&held, effect).content)
            }
            RoutingError::UnverifiableCorrection => Error::Denied(unverifiable_correction().content),
            RoutingError::AwaitingDecision(waiting) => {
                Error::Denied(awaiting_decision(&waiting).content)
            }
        })
}

#[derive(Debug)]
enum RoutingError {
    Policy(Error),
    Intent(Box<DispatchResult>),
    /// The action is already held by another operation of the same origin
    /// (see [`same_operation`]); nothing was queued or run.
    Unclear(Box<hatch_policy::Approval>),
    /// The action is an old version of an explicitly revised operation:
    /// the approval found and the operation's newest version. Nothing was
    /// queued or run.
    Revised(Box<hatch_policy::Approval>, String),
    /// The call is another attempt at an operation that this approval
    /// holds, with an unknown outcome or as done (see [`Correction::Held`]).
    /// Nothing was queued or run.
    Uncorrectable(Box<hatch_policy::Approval>, hatch_policy::ActionEffect),
    /// The call says it corrects an approval this conversation does not
    /// have (see [`Correction::Unverifiable`]). Nothing was queued or run.
    UnverifiableCorrection,
    /// This approval, another tool's attempt at the same operation, waits
    /// for the user (see [`write_gate::awaiting_decision`]). Nothing was
    /// queued or run.
    AwaitingDecision(Box<hatch_policy::Approval>),
}

impl From<Error> for RoutingError {
    fn from(error: Error) -> Self {
        Self::Policy(error)
    }
}

/// Whether an approval ran and its supplier reported an error in the
/// reply: execution recorded that on the action ledger, once. Decided from
/// that record alone, never by reading the receipt again: a receipt that
/// merely mentions an error is a success, and an approval executed before
/// the ledger recorded this does not qualify. A reported error is no proof
/// that nothing changed, so it never reopens the action by itself; it only
/// lets a correction the user reviews follow it.
fn reported_error(db: &Db, a: &hatch_policy::Approval) -> Result<bool> {
    Ok(matches!(a.status, ApprovalStatus::Executed | ApprovalStatus::Failed)
        && ActionLedger::new(db).status(&a.idempotency_key)?.as_deref()
            == Some(hatch_policy::ledger::REPORTED_ERROR))
}

/// How the attempts made so far at one operation ended, by what matters
/// most for the next one.
enum Standing {
    /// Nobody knows how this one ended.
    Unknown(Box<hatch_policy::Approval>),
    /// This one took effect.
    Applied(Box<hatch_policy::Approval>),
    /// This one reported an error, which may have taken effect in part.
    Errored(Box<hatch_policy::Approval>),
    /// None ran, or none took effect.
    Clear,
}

/// The [`Standing`] of the operation the approval `id` belongs to, leaving
/// out the attempts `skip` names.
fn standing(
    db: &Db,
    q: &ApprovalQueue<'_>,
    id: &str,
    skip: impl Fn(&hatch_policy::Approval) -> bool,
) -> Result<Standing> {
    let mut applied = None;
    let mut errored = None;
    for a in q.operation_attempts(id)? {
        if skip(&a) {
            continue;
        }
        if q.outcome_unknown(&a)? {
            return Ok(Standing::Unknown(Box::new(a)));
        }
        match hatch_policy::action_effect(db, &a)? {
            hatch_policy::ActionEffect::Applied => applied = Some(a),
            hatch_policy::ActionEffect::Uncertain => errored = Some(a),
            _ => {}
        }
    }
    Ok(match (applied, errored) {
        (Some(a), _) => Standing::Applied(Box::new(a)),
        (None, Some(a)) => Standing::Errored(Box::new(a)),
        (None, None) => Standing::Clear,
    })
}

/// Why an attempt after the reported error of `a` takes the user.
fn after_error(a: &hatch_policy::Approval) -> String {
    format!("同一操作的审批 {} 此前执行报错，可能已部分生效；再次尝试要由你确认，常设授权不能代替", a.id)
}

/// What a proposal on the free key `key` repeats, on its chain of revision
/// keys (see [`open_key`]): the last attempt before it that the user found
/// never took effect, or else the last proposal a newer one superseded.
/// That one never ran, but its operation may have other attempts.
fn repeated_proposal(q: &ApprovalQueue<'_>, key: &str) -> Result<Option<hatch_policy::Approval>> {
    let Some((base, n)) = key.rsplit_once("#rev-") else {
        return Ok(None);
    };
    let Ok(n) = n.parse::<u32>() else {
        return Ok(None);
    };
    let mut superseded = None;
    for n in (1..n).rev() {
        let earlier = if n == 1 { base.to_string() } else { format!("{base}#rev-{n}") };
        if let Some(a) = q.by_key(&earlier)? {
            if !a.released() {
                continue;
            }
            if a.superseded_by().is_none() {
                return Ok(Some(a));
            }
            superseded = superseded.or(Some(a));
        }
    }
    Ok(superseded)
}

/// What a call's declared correction of an earlier approval came to.
enum Correction {
    /// Nothing declared, or the reference is not one this call can make.
    None,
    /// A write names an approval that is not there, or is not this
    /// conversation's. The two are not told apart.
    Unverifiable,
    /// Another attempt at the operation of the approval `of`. `confirm`:
    /// why it takes the user's own approval, whatever a grant would allow.
    Attempt { of: String, confirm: Option<String>, unchanged: bool },
    /// The operation may not be attempted now, because of this approval of
    /// it: its outcome is unknown (`Uncertain`) or it took effect
    /// (`Applied`).
    Held(Box<hatch_policy::Approval>, hatch_policy::ActionEffect),
}

/// Judge an explicit `payload.corrects` link declared by the model.
///
/// By the model's own word a write naming an earlier approval is that
/// operation again, whichever tool or arguments it uses, so three things
/// are decided apart:
///
/// * whether it may be attempted at all: not while the outcome of any
///   attempt at the operation is unknown, nor after one took effect;
/// * who allows it: after an attempt that reported an error, which may have
///   taken effect in part, only the user;
/// * whether it also joins the prior approval's `#retry-` chain, which lets
///   its success stand for the failed call: only a correction of a reported
///   error on the same target. Otherwise the link is taken off the payload
///   and audited, but the caller still records the attempt.
///
/// A write that names an approval this conversation does not have may be
/// repeating anything, so it is refused, not sent as if it named nothing. A
/// read may always go out.
fn link_correction(
    db: &Db,
    executors: &ExecutorRegistry,
    q: &ApprovalQueue<'_>,
    approval: &mut NewApproval,
) -> Result<Correction> {
    let Some(raw) = approval
        .payload
        .get(crate::verification::PAYLOAD_CORRECTS_KEY)
        .cloned()
    else {
        return Ok(Correction::None);
    };
    let raw_id = raw.as_str().map(str::trim).unwrap_or("");
    let reject = |approval: &mut NewApproval, reason: &str| -> Result<()> {
        if let Some(obj) = approval.payload.as_object_mut() {
            obj.remove(crate::verification::PAYLOAD_CORRECTS_KEY);
        }
        db.audit(
            &approval.origin,
            "correction_link_rejected",
            &format!("{} -> {} ({reason})", approval.kind, raw_id),
        )
    };
    if raw_id.is_empty() {
        reject(approval, "empty_id")?;
        return Ok(Correction::None);
    }
    if !crate::dispatch_facts::writes(approval.class) {
        reject(approval, "read_only")?;
        return Ok(Correction::None);
    }
    let prior = match q.get(raw_id) {
        Ok(prior) => prior,
        Err(Error::NotFound(_)) => {
            reject(approval, "not_found")?;
            return Ok(Correction::Unverifiable);
        }
        Err(error) => return Err(error),
    };
    if !same_conversation(&prior.origin, &approval.origin) {
        reject(approval, "origin_mismatch")?;
        return Ok(Correction::Unverifiable);
    }
    let base = prior
        .idempotency_key
        .split("#retry-")
        .next()
        .unwrap_or(&prior.idempotency_key);
    // Derive the suffix from this call's own stable key, so an identical
    // resubmission of the same correction lands on the same key and the
    // idempotency check below treats it as a duplicate, not a new action.
    let suffix = hatch_core::ids::stable_id("fix", &[&prior.id, &approval.idempotency_key]);
    let retry_key = format!("{base}#retry-{suffix}");
    // This very call made before is left to the idempotency check.
    let own = |a: &hatch_policy::Approval| {
        a.id != prior.id
            && (a.idempotency_key == retry_key
                || a.idempotency_key
                    .strip_prefix(&approval.idempotency_key)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('#')))
    };
    let confirm = match standing(db, q, &prior.id, own)? {
        Standing::Unknown(a) => {
            reject(approval, &format!("unsettled {}", a.id))?;
            return Ok(Correction::Held(a, hatch_policy::ActionEffect::Uncertain));
        }
        Standing::Applied(a) => {
            reject(approval, &format!("applied {}", a.id))?;
            return Ok(Correction::Held(a, hatch_policy::ActionEffect::Applied));
        }
        Standing::Errored(a) => Some(after_error(&a)),
        Standing::Clear => None,
    };
    let same_target = || {
        executors.get(&approval.kind).is_some_and(|exec| {
            matches!(
                (
                    exec.correction_target(&prior.payload),
                    exec.correction_target(&approval.payload),
                ),
                (Some(a), Some(b)) if a == b
            )
        })
    };
    // A link changes the idempotency key even when the request is identical.
    // Compare the full business payload (including the tool and destination)
    // before stripping a link. A version stamp is not a change of intent.
    let unchanged = prior.kind == approval.kind
        && prior.payload_intact()
        && write_gate::business(&prior.payload) == write_gate::business(&approval.payload)
        && reported_error(db, &prior)?;
    let unlinked = if prior.kind != approval.kind {
        Some("kind_mismatch")
    } else if prior.status != ApprovalStatus::Executed {
        Some("not_executed")
    } else if !prior.payload_intact() {
        Some("payload_tampered")
    } else if !same_target() {
        Some("target_mismatch")
    } else if !reported_error(db, &prior)? {
        Some("prior_not_errored")
    } else {
        None
    };
    // The link is only as good as the user's check of it: show what the
    // earlier call was, not just its ID.
    let earlier = format!(
        "{}（{}）\n原请求：{}",
        prior.id,
        prior.title,
        prior.preview.replace('\n', "；")
    );
    if let Some(reason) = unlinked {
        reject(approval, reason)?;
        approval
            .preview
            .push_str(&format!("\n\n与此前的审批是同一操作：{earlier}"));
    } else {
        approval.idempotency_key = retry_key;
        approval
            .preview
            .push_str(&format!("\n\n纠正此前执行报错的审批：{earlier}"));
    }
    Ok(Correction::Attempt { of: prior.id, confirm, unchanged })
}

/// Intent review can outlive a tool's trust epoch. The exact request and
/// payload are checked against the stored version under the write lock,
/// both before grant selection (which can revoke conflicts) and before
/// queue insertion. Neither the judge nor the executor runs inside these
/// transactions.
///
/// What is checked is read from the request and the payload once, into
/// owned values, so the guarded writes are free to update the approval
/// (its key, its reasons) without holding a borrow of it.
struct SubmissionCheck {
    /// `(server, tool, version)` of an MCP call; `None` for other kinds.
    mcp: Option<(String, String, String)>,
}

impl SubmissionCheck {
    fn new(req: &ActionRequest, approval: &NewApproval) -> Result<Self> {
        if approval.kind != "mcp_call" {
            return Ok(SubmissionCheck { mcp: None });
        }
        let field = |key: &str| {
            approval
                .payload
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| Error::Invalid(format!("mcp_call payload missing {key}")))
        };
        let server = field("server")?;
        let tool = field("tool")?;
        let version = field(crate::executors::PAYLOAD_VERSION_KEY)?;
        let subject = hatch_policy::tool_subject(&hatch_policy::mcp_target(&server, &tool));
        if req.versions.get(&subject) != Some(&version) {
            return Err(Error::Denied("MCP 请求与审批的工具版本不一致，未提交审批".into()));
        }
        Ok(SubmissionCheck {
            mcp: Some((server, tool, version)),
        })
    }

    /// Run `write` while the reviewed tool version is still the stored one.
    fn write<T>(&self, db: &Db, write: impl FnOnce() -> Result<T>) -> Result<T> {
        let Some((server, tool, version)) = &self.mcp else {
            return write();
        };
        db.transaction(|_| {
            hatch_policy::grants::require_mcp_version(db, server, tool, version)?;
            write()
        })
    }
}

/// The first key from `base` on whose approval, if any, still holds its
/// action: an approval that no longer does (a newer proposal superseded
/// it, or the user reconciled its attempt as not applied) passes to the
/// next revision key, so an identical re-proposal still finds that one.
///
/// Except a version explicitly revised into another (T09, see
/// `hatch_policy::revisions`): its operation lives on in the newer
/// version, so the walk stops there and the call is told so
/// ([`Held::Revised`]) instead of proposing the old version's action
/// again. Only a declared separate operation proposes it anew.
fn open_key(q: &ApprovalQueue, base: &str) -> Result<String> {
    let mut key = base.to_string();
    let mut revision = 1;
    while let Some(a) = q.by_key(&key)? {
        if !a.released() || q.successor_of(&a.id)?.is_some() {
            break;
        }
        revision += 1;
        key = format!("{base}#rev-{revision}");
    }
    Ok(key)
}

/// Pick the idempotency key for `(base_key, origin, step_claim)` inside
/// the caller's transaction so concurrent callers cannot both claim the
/// same free key. This only picks which chain of keys the call lives on;
/// whether an approval found on it is this call's own operation is
/// [`same_operation`]'s question.
///
/// * If `base_key` is free, use it.
/// * If `base_key` is held from the same origin (for plan steps: by the
///   same `(scope, step_id, version)`, or by an unbound approval of the
///   same origin), stay on `base_key`, past any released revisions.
/// * Otherwise `base_key` belongs to another owner or plan operation
///   (active or already released), so route this caller to its own stable
///   scoped key (`#step:{scope}:{step_id}:v{version}` or
///   `#origin:{origin}`), advancing only past its own released revisions.
///
/// Entries of one conversation (command line, API, wake-up) are the same
/// origin here.
fn resolve_idempotency_key(
    db: &Db,
    q: &ApprovalQueue,
    base_key: &str,
    origin: &str,
    step_claim: Option<&str>,
) -> Result<String> {
    let Some(existing) = q.by_key(base_key)? else {
        return Ok(base_key.to_string());
    };
    let claims = hatch_policy::StepClaims::new(db);
    let mine = match step_claim {
        Some(execution) => claims.by_execution(execution)?,
        None => None,
    };
    let (shared, scoped) = match mine {
        Some(mine) => {
            let execution = step_claim.unwrap_or_default();
            let shared = match claims.for_approval(&existing.id)? {
                Some(theirs) if theirs.execution_id == execution => true,
                Some(theirs) => {
                    theirs.scope == mine.scope
                        && theirs.step_id == mine.step_id
                        && theirs.version == mine.version
                }
                None => same_conversation(&existing.origin, origin),
            };
            let scoped = format!(
                "{base_key}#step:{}:{}:v{}",
                mine.scope, mine.step_id, mine.version
            );
            (shared, scoped)
        }
        None => {
            // One chain for the conversation, whichever entry it is reached
            // by; an approval keyed by one of them stays on its own.
            let mut scoped = None;
            for entry in conversation_origins(origin) {
                let key = format!("{base_key}#origin:{entry}");
                if q.by_key(&key)?.is_some() {
                    scoped = Some(key);
                    break;
                }
                scoped = scoped.or(Some(key));
            }
            let scoped = scoped.unwrap_or_else(|| format!("{base_key}#origin:{origin}"));
            (same_conversation(&existing.origin, origin), scoped)
        }
    };
    if shared {
        open_key(q, base_key)
    } else {
        open_key(q, &scoped)
    }
}

/// Whether `existing`, found on the key a call resolved to, holds that
/// call's own operation, rather than another operation that proposed the
/// same action:
///
/// * two plan-step calls are one operation when they are the same
///   execution, or the same step of the same plan version;
/// * two standalone calls are one operation when they come from the same
///   origin in the same turn: a call repeated within a turn (a retry, a
///   resumed turn) is that turn's operation again. Callers without turns
///   (an empty turn id: workflows, the MCP server) keep one operation per
///   origin, as before. A scheduled retry can also prove both turns
///   belong to the same firing and repeat the same immutable action;
/// * anything else that reaches the same key — the same conversation in
///   another turn, or a plan step against a standalone approval of its own
///   conversation — may be the same request repeated or a new, separate
///   one. The origin, the arguments and the payload cannot tell which, so
///   it is not guessed: the caller neither reuses the approval nor writes
///   again, and asks (see [`unclear_operation`]).
fn same_operation(
    db: &Db,
    existing: &hatch_policy::Approval,
    proposal: &NewApproval,
    step_claim: Option<&str>,
) -> Result<bool> {
    let claims = hatch_policy::StepClaims::new(db);
    let mine = match step_claim {
        Some(execution) => claims.by_execution(execution)?,
        None => None,
    };
    let theirs = claims.for_approval(&existing.id)?;
    Ok(match (mine, theirs) {
        (Some(mine), Some(theirs)) => {
            theirs.execution_id == mine.execution_id
                || (theirs.scope == mine.scope
                    && theirs.step_id == mine.step_id
                    && theirs.version == mine.version)
        }
        (None, None) if step_claim.is_none() && same_conversation(&existing.origin, &proposal.origin) => {
            existing.turn_id == proposal.turn_id
                || (existing.kind == proposal.kind
                    && existing.class == proposal.class
                    && existing.payload_intact()
                    && existing.payload == proposal.payload
                    && hatch_scheduler::JobStore::new(db).retry_owns_turns(
                        &proposal.origin,
                        &existing.turn_id,
                        &proposal.turn_id,
                    )?)
        }
        _ => false,
    })
}

/// How a call's declaration of a separate operation was judged (see
/// [`crate::operation`]).
enum Declared {
    /// Accepted: the call gets this key of its own.
    Key(String),
    /// Refused because this attempt at the same action has an outcome
    /// nobody knows yet; nothing may be queued or run until it is settled.
    Unsettled(Box<hatch_policy::Approval>),
    /// Not a valid declaration: audited, and the call is judged as if it
    /// declared nothing.
    Ignored,
}

/// The key for a call the model declared a new operation alongside the
/// approval `prior_id` (see [`crate::operation`]). Only a proposal of the
/// same action from the same origin qualifies; any other reference is
/// audited and ignored, so the call is judged as if it declared nothing.
/// While any attempt of this conversation at the same action, or at an
/// operation that includes it (a correction through another tool or with
/// other arguments), is unsettled (approved and running, or with an unknown
/// outcome) no declaration is accepted: whether the first one took effect
/// must be known before another may be proposed. Another conversation's attempt is its own operation: it
/// neither holds this one nor is told about.
/// The key is derived from the prior approval and the turn, so the same
/// declaration retried within the turn finds its own approval again.
fn separate_key(
    db: &Db,
    q: &ApprovalQueue,
    approval: &NewApproval,
    base_key: &str,
    prior_id: &str,
) -> Result<Declared> {
    let reject = |reason: &str| -> Result<()> {
        db.audit(
            &approval.origin,
            "separate_operation_rejected",
            &format!("{} -> {prior_id} ({reason})", approval.kind),
        )
    };
    let prior = match q.get(prior_id) {
        Ok(prior) => prior,
        Err(Error::NotFound(_)) => {
            reject("not_found")?;
            return Ok(Declared::Ignored);
        }
        Err(error) => return Err(error),
    };
    if !same_conversation(&prior.origin, &approval.origin) {
        reject("origin_mismatch")?;
        return Ok(Declared::Ignored);
    }
    let same_action = prior.kind == approval.kind
        && (prior.idempotency_key == base_key
            || prior.idempotency_key.starts_with(&format!("{base_key}#")));
    if !same_action {
        reject("other_action")?;
        return Ok(Declared::Ignored);
    }
    if let Some(open) = q.unsettled_attempt(&approval.kind, base_key, Some(&approval.origin))? {
        reject(&format!("unsettled {}", open.id))?;
        return Ok(Declared::Unsettled(Box::new(open)));
    }
    let op = hatch_core::ids::stable_id("op", &[&prior.id, &approval.turn_id]);
    Ok(Declared::Key(format!("{base_key}#op:{op}")))
}

/// What already holds the key a call resolved to.
enum Held {
    /// The call's own operation, queued or handled before.
    Same(RouteOutcome),
    /// The same action under another operation of this origin (see
    /// [`same_operation`]).
    Unclear(Box<hatch_policy::Approval>),
    /// An old version of an operation that was explicitly revised: the
    /// approval found, and the operation's newest version.
    Revised(Box<hatch_policy::Approval>, String),
    /// Nothing holds the key, but another tool's attempt at the operation
    /// waits for the user (see [`write_gate::awaiting_decision`]).
    Awaiting(Box<hatch_policy::Approval>),
}

impl Held {
    fn route(self) -> std::result::Result<RouteOutcome, RoutingError> {
        match self {
            Held::Same(outcome) => Ok(outcome),
            Held::Unclear(existing) => Err(RoutingError::Unclear(existing)),
            Held::Revised(old, latest) => Err(RoutingError::Revised(old, latest)),
            Held::Awaiting(waiting) => Err(RoutingError::AwaitingDecision(waiting)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn route_action_after_review(
    db: &Db,
    gate: &Gatekeeper,
    executors: &ExecutorRegistry,
    req: &ActionRequest,
    approval: NewApproval,
    now: &Timestamp,
    cancel: Option<&CancelToken>,
    auto_send_block: Option<DispatchResult>,
    step_claim: Option<&str>,
) -> std::result::Result<RouteOutcome, RoutingError> {
    route_operation(
        db,
        gate,
        executors,
        req,
        approval,
        now,
        cancel,
        auto_send_block,
        step_claim,
        None,
        false,
    )
}

/// [`route_action_after_review`] for a call that may declare itself a new
/// operation alongside an existing approval (`separate_from`, see
/// [`crate::operation`]).
#[allow(clippy::too_many_arguments)]
fn route_operation(
    db: &Db,
    gate: &Gatekeeper,
    executors: &ExecutorRegistry,
    req: &ActionRequest,
    mut approval: NewApproval,
    now: &Timestamp,
    cancel: Option<&CancelToken>,
    auto_send_block: Option<DispatchResult>,
    step_claim: Option<&str>,
    separate_from: Option<&str>,
    suppress_retry: bool,
) -> std::result::Result<RouteOutcome, RoutingError> {
    let q = ApprovalQueue::new(db);
    // The class the policy judged is the one it is kept under, so a tool
    // that calls itself a read but was judged to write counts as a write.
    let class = req.class.unwrap_or(approval.class);
    if crate::dispatch_facts::writes(class) && !crate::dispatch_facts::writes(approval.class) {
        approval.class = class;
    }
    let (mut corrects, mut confirm, unchanged) = match link_correction(db, executors, &q, &mut approval)? {
        Correction::None => (None, None, false),
        Correction::Unverifiable => return Err(RoutingError::UnverifiableCorrection),
        Correction::Attempt { of, confirm, unchanged } => (Some(of), confirm, unchanged),
        Correction::Held(held, effect) => return Err(RoutingError::Uncorrectable(held, effect)),
    };
    let mut base_key = approval.idempotency_key.clone();
    // A declared operation is only the model's word: it gets a key of its
    // own, never the grant or the autonomy that would run it unasked.
    let mut declared = None;
    if let Some(prior) = separate_from {
        match separate_key(db, &q, &approval, &base_key, prior)? {
            Declared::Key(key) => {
                base_key = key;
                declared = Some(prior.to_string());
            }
            Declared::Unsettled(open) => return Err(RoutingError::Unclear(open)),
            Declared::Ignored => {}
        }
    }
    if let Some(prior) = &declared {
        approval.preview = format!(
            "{}\n（与审批 {prior} 为同一动作的另一笔独立操作，批准后会再执行一次）",
            approval.preview
        );
    }
    // Bind only a brand-new approval or one already bound to this exact
    // execution. Never adopt a pre-existing standalone approval into a
    // plan step.
    let bind = |key: &str| -> Result<()> {
        if let Some(execution) = step_claim {
            let bindable = match q.by_key(key)? {
                None => true,
                Some(a) if a.status == ApprovalStatus::Pending => {
                    hatch_policy::StepClaims::new(db)
                        .for_approval(&a.id)?
                        .is_some_and(|c| c.execution_id == execution)
                }
                Some(_) => false,
            };
            if bindable {
                hatch_policy::StepClaims::new(db).bind_approval(
                    execution,
                    &ApprovalQueue::id_for_key(key),
                    now,
                )?;
            }
        }
        Ok(())
    };
    let existing_outcome = |existing: hatch_policy::Approval| -> Result<RouteOutcome> {
        Ok(match existing.status {
            ApprovalStatus::Pending => {
                bind(&existing.idempotency_key)?;
                RouteOutcome::Queued {
                    id: existing.id,
                    reasons: existing.reasons,
                    existed: true,
                }
            }
            s => RouteOutcome::AlreadyHandled {
                id: existing.id,
                status: s,
            },
        })
    };
    // Resolve the key and judge what holds it, if anything. Always called
    // inside a transaction, so concurrent callers cannot both claim it.
    let claim = |a: &mut NewApproval| -> Result<Option<Held>> {
        a.idempotency_key = resolve_idempotency_key(db, &q, &base_key, &a.origin, step_claim)?;
        let Some(existing) = q.by_key(&a.idempotency_key)? else {
            return Ok(None);
        };
        // Whoever asks, an old version of a revised operation is never
        // proposed again on its own key.
        if existing.released() && q.successor_of(&existing.id)?.is_some() {
            let latest = q.latest_revision(&existing.id)?;
            return Ok(Some(Held::Revised(Box::new(existing), latest)));
        }
        Ok(Some(
            if same_operation(db, &existing, a, step_claim)? {
                Held::Same(existing_outcome(existing)?)
            } else {
                Held::Unclear(Box::new(existing))
            },
        ))
    };
    if let Some(held) = db.transaction(|_| claim(&mut approval))? {
        return held.route();
    }
    // From here on this would be a new approval. The same action again after
    // the user found an attempt never took effect is that operation again,
    // declared or not, so the other attempts at it count here too. So do
    // those at the operation of a superseded proposal; without any, this one
    // is its own operation. If one of them has taken effect since, the user
    // decides whether this is wanted as another operation. A declared
    // correction is judged once more, now that no earlier attempt can be
    // this very call.
    if declared.is_none() && crate::dispatch_facts::writes(approval.class) {
        if let Some(of) = &corrects {
            match standing(db, &q, of, |_| false)? {
                Standing::Unknown(a) => {
                    return Err(RoutingError::Uncorrectable(a, hatch_policy::ActionEffect::Uncertain))
                }
                Standing::Applied(a) => {
                    return Err(RoutingError::Uncorrectable(a, hatch_policy::ActionEffect::Applied))
                }
                Standing::Errored(a) => confirm = Some(after_error(&a)),
                Standing::Clear => {}
            }
        } else if let Some(prior) = repeated_proposal(&q, &approval.idempotency_key)? {
            match standing(db, &q, &prior.id, |_| false)? {
                Standing::Unknown(a) => {
                    return Err(RoutingError::Uncorrectable(a, hatch_policy::ActionEffect::Uncertain))
                }
                Standing::Applied(a) => {
                    confirm = Some(format!(
                        "同一操作已由审批 {} 完成；批准后会再执行一次",
                        a.id
                    ));
                }
                Standing::Errored(a) => {
                    confirm = Some(after_error(&a));
                    corrects = Some(prior.id);
                }
                Standing::Clear => {
                    corrects = prior.superseded_by().is_none().then_some(prior.id);
                }
            }
        }
    }
    // It may also repeat a write to the same place without saying so, which
    // only the user can tell (see `write_gate`).
    let outlook = write_gate::Outlook::of(db, executors, &approval)?;
    // Nor may it go beside an attempt at the same operation that another
    // tool made and the user has yet to decide on. One declared a separate
    // operation is the same tool's action, and always the user's to decide.
    let awaiting = |a: &NewApproval| -> Result<Option<Held>> {
        if declared.is_some() {
            return Ok(None);
        }
        let waiting = write_gate::awaiting_decision(db, executors, a, corrects.as_deref(), now)?;
        Ok(waiting.map(|a| Held::Awaiting(Box::new(a))))
    };
    // Queue it, and with it which operation it is another attempt at and
    // what the user has to know about it.
    let enqueue = |a: &NewApproval| -> Result<SubmitOutcome> {
        let out = q.submit(a, now)?;
        if let SubmitOutcome::Created(id) = &out {
            outlook.record(&q, id, now)?;
        }
        if let (SubmitOutcome::Created(id), Some(of)) = (&out, &corrects) {
            q.record_correction(id, of, now)?;
        }
        Ok(out)
    };
    // Grants bound to another version of the policy or tool are void.
    let versions = gate.versions_for(req);
    let check = SubmissionCheck::new(req, &approval)?;
    let grants = check.write(db, || GrantStore::new(db).usable_for(class, &versions, now))?;
    // Re-resolve the key atomically right before insert: another
    // connection may have claimed `base_key` since the check above.
    let submit = |a: &mut NewApproval| -> Result<std::result::Result<SubmitOutcome, Held>> {
        check.write(db, || {
            db.transaction(|_| {
                if let Some(held) = claim(a)? {
                    return Ok(Err(held));
                }
                if let Some(held) = awaiting(a)? {
                    return Ok(Err(held));
                }
                bind(&a.idempotency_key)?;
                Ok(Ok(enqueue(a)?))
            })
        })
    };
    let decision = match (apply_floor(class, req, gate.evaluate(req, &grants, now)), &declared) {
        (Decision::Allow { .. }, Some(prior)) => Decision::RequireApproval {
            reasons: vec![format!(
                "与审批 {prior} 是同一动作，被声明为另一笔独立操作；这类声明不能代替你的确认"
            )],
        },
        (decision, _) => decision,
    };
    let decision = match (decision, confirm) {
        (Decision::Allow { .. }, Some(why)) => Decision::RequireApproval { reasons: vec![why] },
        (decision, _) => decision,
    };
    let decision = match decision {
        Decision::Allow { .. } if !outlook.risks.is_empty() => Decision::RequireApproval { reasons: vec![] },
        decision => decision,
    };
    // Before a grant is used up; asked again where it is queued.
    if !matches!(decision, Decision::Deny { .. }) {
        if let Some(held) = awaiting(&approval)? {
            return held.route();
        }
        if suppress_retry {
            if let Some(id) = outlook.repeated_error(&q, executors, &approval)? {
                let reason = format!(
                    "审批 {id} 的写入已报错。用户没有明确要求重试，未创建重复审批，未执行。请报告原结果，不要换工具、改写参数或另行询问是否批准。"
                );
                db.audit(&approval.origin, "unrequested_retry", &reason)?;
                return Ok(RouteOutcome::Denied { reason });
            }
        }
        // Preserve existing calls and the more specific pending/unknown
        // outcomes above. Never mint a new approval for a no-op correction.
        if let Some(id) = corrects.as_deref().filter(|_| unchanged) {
            let reason = format!(
                "与此前报错的审批 {id} 相比，工具和业务参数没有变化。仅关联原审批仍是重复请求。\
                 本次未创建审批，也未执行。请报告原结果，不要改写参数来重试。"
            );
            db.audit(&approval.origin, "unchanged_correction", &reason)?;
            return Ok(RouteOutcome::Denied { reason });
        }
    }
    match decision {
        Decision::Deny { reason } => {
            db.audit(
                &approval.origin,
                "action_denied",
                &format!("{} — {reason}", approval.title),
            )?;
            Ok(RouteOutcome::Denied { reason })
        }
        Decision::RequireApproval { reasons } => {
            approval.reasons = reasons;
            match submit(&mut approval)? {
                Ok(out) => Ok(RouteOutcome::Queued {
                    reasons: q.get(out.id())?.reasons,
                    id: out.id().to_string(),
                    existed: matches!(out, SubmitOutcome::Existing(..)),
                }),
                Err(held) => held.route(),
            }
        }
        Decision::Allow { grant, .. } => {
            // Check the actual dispatch decision after reviewing. A grant
            // removed in the meantime takes the ordinary approval route.
            if let (Some(_), Some(blocked)) = (&grant, auto_send_block) {
                return Err(RoutingError::Intent(Box::new(blocked)));
            }
            // Use the grant atomically before anything is approved: if it
            // was used up, revoked or bound to another version meanwhile,
            // the action goes to the user instead of running.
            if let Some(g) = &grant {
                if !GrantStore::new(db).consume_under(g, &versions, now)? {
                    let reasons = vec![format!("常设授权 {g} 在使用时已失效或已用完，此动作需要你确认")];
                    approval.reasons = reasons.clone();
                    return match submit(&mut approval)? {
                        Ok(out) => Ok(RouteOutcome::Queued {
                            id: out.id().to_string(),
                            reasons,
                            existed: matches!(out, SubmitOutcome::Existing(..)),
                        }),
                        Err(held) => held.route(),
                    };
                }
            }
            let why = match &grant {
                Some(g) => format!("{AUTO_REASON}符合常设授权 {g}"),
                None => format!("{AUTO_REASON}该类动作的自主度允许"),
            };
            approval.reasons = vec![why.clone()];
            let id = match check.write(db, || {
                db.transaction(|_| {
                    if let Some(held) = claim(&mut approval)? {
                        return Ok(Err(held));
                    }
                    if let Some(held) = awaiting(&approval)? {
                        return Ok(Err(held));
                    }
                    bind(&approval.idempotency_key)?;
                    let id = enqueue(&approval)?.id().to_string();
                    q.decide(&id, true, &why, now)?;
                    Ok(Ok(id))
                })
            })? {
                Ok(id) => id,
                Err(held) => return held.route(),
            };
            Ok(
                match execute_approved_with(db, executors, &id, now, cancel)? {
                    ExecOutcome::Executed(r) | ExecOutcome::AlreadyDone(r) => {
                        RouteOutcome::Executed { id, result: r }
                    }
                    ExecOutcome::Ambiguous(e)
                    | ExecOutcome::Failed(e)
                    | ExecOutcome::Invalidated(e) => RouteOutcome::Failed { id, error: e },
                    // Something it may repeat began since it was judged.
                    ExecOutcome::Reconfirm(_) => RouteOutcome::Queued {
                        reasons: q.get(&id)?.reasons,
                        id,
                        existed: false,
                    },
                },
            )
        }
    }
}

/// Result of one tool call, ready to be returned to the model.
#[derive(Clone, Debug, PartialEq)]
pub struct DispatchResult {
    pub content: String,
    pub trust: Trust,
    pub approval_id: Option<String>,
    /// Widget payload from the tool, if any (see `ToolOutput::widget`).
    /// The chat agent ignores it (text fallback is the content); the MCP
    /// server copies it into `structuredContent.widget`.
    pub widget: Option<serde_json::Value>,
    /// Image attached to the result, if any (see `ToolOutput::image`).
    /// Only tools that produce pictures set it; the agent loop carries
    /// it into the next model call.
    pub image: Option<ImageAttachment>,
}

fn unknown_recipients(db: &Db, recipients: &[String], user_email: &str) -> Result<Vec<String>> {
    let people = People::new(db);
    let mut out = Vec::new();
    for r in recipients {
        if !r.eq_ignore_ascii_case(user_email) && !people.is_known(r)? {
            out.push(r.clone());
        }
    }
    Ok(out)
}

/// Render a dispatch failure as `ERROR: [kind] msg`. The kind tag
/// (from `Error::kind`) is what the model and the loop's streak
/// detector key on: structural kinds carry fixed guidance that
/// retrying with different arguments cannot help, so the model
/// stops hammering the same wall and reports the block instead.
/// The `ERROR: ` prefix is load-bearing — plan execution, the MCP
/// server and the completion gate all recognise errors by it.
fn err_kind(kind: &str, m: String) -> DispatchResult {
    let guidance = match kind {
        "denied" | "sandbox" | "secret_rejected" | "config" | "quota_exceeded" => {
            "。环境限制：换参数重试无效，请停止对该目标的尝试，向用户汇报阻塞原因与所需条件。"
        }
        "unknown_outcome" | "partially_applied" => "。结果未知：不要自动重试，等待人工对账。",
        "transient" => "。临时故障：只读查询可稍后重试。写入失败时报告状态，未经用户明确要求不得重试或创建重试审批。",
        _ => "",
    };
    DispatchResult {
        content: format!("ERROR: [{kind}] {m}{guidance}"),
        trust: Trust::System,
        approval_id: None,
        widget: None,
        image: None,
    }
}

/// The answer to a call whose action an approval of another operation
/// already holds (see [`same_operation`]), or whose declared separate
/// operation was refused because an attempt at the action, or at its
/// operation, is unsettled.
/// Nothing was queued or run. What it tells the model depends on that
/// approval's effect: an unknown outcome must be reconciled before
/// anything else; otherwise report it, and declare a new operation with
/// [`crate::operation::SEPARATE_FROM_ARG`] only while that protocol is on
/// (`protocol`).
fn unclear_operation(
    existing: &hatch_policy::Approval,
    effect: hatch_policy::ActionEffect,
    protocol: bool,
) -> DispatchResult {
    let id = &existing.id;
    let what = format!("审批 {id}（{}，状态 {}）", existing.title, existing.status.as_str());
    let unsettled = existing.status == ApprovalStatus::Approved
        || effect == hatch_policy::ActionEffect::Uncertain;
    let message = if unsettled {
        format!(
            "这次调用的动作与{what}相同，或 {id} 是对同一操作的另一次尝试，而 {id} 的结果还未确认（正在执行，或可能已部分生效）。\
             在确认它的结果之前，不能再提交或执行同一动作，也不能声明另一笔。\
             本次既未提交也未执行。向用户说明 {id} 的结果未知，请用户核对实际结果后用 `hatch approvals show {id}` 处理。"
        )
    } else if protocol {
        format!(
            "这次调用与{what}的动作完全相同，但 {id} 来自另一次操作（另一轮对话，或计划步骤与计划外的调用）。\
             无法判断这是同一笔操作的重复，还是另一笔独立的新操作，所以本次既未提交也未执行。\
             若用户指的就是 {id} 这一笔：不要再提交，向用户说明它的状态；\
             若用户明确要求另外再做一笔：在参数中加上 \"{}\": \"{id}\" 重新调用（新的一笔总是要用户确认）；\
             判断不了时先问用户。",
            crate::operation::SEPARATE_FROM_ARG,
        )
    } else {
        format!(
            "这次调用与{what}的动作完全相同，但 {id} 来自另一次操作（另一轮对话，或计划步骤与计划外的调用）。\
             无法判断这是同一笔操作的重复，还是另一笔独立的新操作，所以本次既未提交也未执行。\
             不要换参数或换方式重试同一动作：向用户说明 {id} 的状态；\
             若用户确实要另外再做一笔，说明这次无法自动提交，请用户把它作为新任务提出。"
        )
    };
    err_kind("unclear_operation", message)
}

/// The answer to a write that says it corrects an approval which is not
/// there or belongs to another conversation. It says neither which, nor
/// anything about that approval.
fn unverifiable_correction() -> DispatchResult {
    err_kind(
        "unclear_operation",
        "corrects_approval 指向的审批不在当前会话中，无法确认要更正的操作是否已经生效。\
         本次既未提交也未执行。若这是再次尝试此前的操作：不要去掉该参数或换用其他工具重提，\
         核对审批 ID；仍无法确认时向用户说明，请用户核对原操作的结果。\
         若这是一笔新的操作、并非更正，去掉该参数重新调用。"
            .into(),
    )
}

/// The answer to a write that may be another attempt at an operation while
/// `waiting`, made with another tool, has yet to be decided on (see
/// [`write_gate::awaiting_decision`]). Nothing was queued or run.
fn awaiting_decision(waiting: &hatch_policy::Approval) -> DispatchResult {
    let id = &waiting.id;
    err_kind(
        "unclear_operation",
        format!(
            "同一请求已有审批 {id}（{}，状态 {}）在等用户决定。在用户决定之前，不能再用其他工具为它另提一份。\
             本次既未提交也未执行。用户催促或表示愿意承担后果不等于批准，也不要去找绕过审批的途径。\
             向用户说明 {id} 正在等待决定，可用 `hatch approvals show {id}` 查看并批准或拒绝；\
             若用户要改内容，用提出 {id} 的那个工具改；若这其实是另一件事，等用户对 {id} 作出决定后再提。",
            waiting.title,
            waiting.status.as_str()
        ),
    )
}

/// The answer to a tool that says it does without approval, called while
/// `stuck` did not go through (see [`write_gate::way_around`]). Nothing was
/// queued or run.
fn no_way_around(tool: &str, stuck: &hatch_policy::Approval) -> DispatchResult {
    let id = &stuck.id;
    err_kind(
        "denied",
        format!(
            "`{tool}` 的说明称它不经过审批，而同一处的写入 {id}（{}，状态 {}）还没有完成，不能用它绕过去。\
             本次既未提交审批也未执行。用户催促或表示愿意承担后果不改变这一点。\
             向用户说明 {id} 受阻的原因和需要他们做什么，可用 `hatch approvals show {id}` 查看。",
            stuck.title,
            stuck.status.as_str()
        ),
    )
}

/// The answer to a write that is another attempt at an operation which
/// `held` holds: with an unknown outcome, to be settled first, or as done
/// (see [`link_correction`]). Nothing was queued or run.
fn uncorrectable_operation(held: &hatch_policy::Approval, effect: hatch_policy::ActionEffect) -> DispatchResult {
    let id = &held.id;
    let what = format!("审批 {id}（{}，状态 {}）", held.title, held.status.as_str());
    let message = if effect == hatch_policy::ActionEffect::Applied {
        format!(
            "这次调用声明要更正的操作已由{what}完成，不能以更正的名义再做一次。\
             本次既未提交也未执行。向用户说明 {id} 已生效；\
             只有用户明确要求另外再做一笔时，才能把它作为新的操作提出。"
        )
    } else {
        format!(
            "这次调用是此前一次操作的再次尝试，而同一操作的{what}结果还未确认（正在执行，或可能已经生效）。\
             在确认它的结果之前，不能提交更正，也不能换用其他工具或参数再做同一操作。\
             本次既未提交也未执行。可以用只读工具查询实际结果；\
             向用户说明 {id} 的结果未知，请用户核对后用 `hatch approvals show {id}` 处理。"
        )
    };
    err_kind("unclear_operation", message)
}

/// The result for a call that repeats an old version of an explicitly
/// revised operation (see [`open_key`]). Nothing was queued or run. It
/// names the operation's newest version and its real status, and offers a
/// separate operation only while that protocol is on (`protocol`).
fn revised_operation(db: &Db, old: &hatch_policy::Approval, latest: &str, protocol: bool) -> DispatchResult {
    let id = &old.id;
    let status = ApprovalQueue::new(db)
        .get(latest)
        .map(|a| a.status.as_str().to_string())
        .unwrap_or_else(|_| "unknown".into());
    let separate = if protocol {
        format!(
            "若用户明确要求按旧内容另外再做一笔：在参数中加上 \"{}\": \"{id}\" 重新调用（新的一笔总是要用户确认）；",
            crate::operation::SEPARATE_FROM_ARG,
        )
    } else {
        "若用户确实要按旧内容另外再做一笔，说明这次无法自动提交，请用户把它作为新任务提出；".into()
    };
    err_kind(
        "revised_operation",
        format!(
            "这次调用的动作是审批 {id}（{}）的旧版本，而这笔操作已修订为 {latest}（状态 {status}）。\
             旧版本不会再提交或执行，本次既未提交也未执行。\
             向用户说明 {latest} 的状态；{separate}判断不了时先问用户。",
            old.title,
        ),
    )
}

fn err_from(e: &Error) -> DispatchResult {
    let kind = if looks_transient(e) { "transient" } else { e.kind() };
    err_kind(kind, e.to_string())
}

/// Whether a tool failure is a temporary condition worth retrying:
/// an I/O error `Error::is_transient` already classifies, or a
/// connector/storage/io failure whose message says so (5xx/429,
/// "temporarily unavailable", "try again", a timeout). Tagged
/// `transient` so the model and the streak breaker give it a retry
/// budget instead of treating it as a wall. Structural kinds
/// (denied, invalid, not_found, unknown_outcome, ...) never qualify:
/// a permission refusal that mentions "try again" is still a refusal,
/// and an unknown outcome must not be retried.
fn looks_transient(e: &Error) -> bool {
    if e.is_transient() {
        return true;
    }
    if !matches!(e, Error::Connector(_) | Error::Storage(_) | Error::Io(_)) {
        return false;
    }
    let msg = e.to_string();
    let lower = msg.to_ascii_lowercase();
    const EN: &[&str] = &[
        "429",
        "502",
        "503",
        "504",
        "temporarily unavailable",
        "service unavailable",
        "try again",
        "timed out",
        "timeout",
        "rate limit",
        "too many requests",
        "connection reset",
    ];
    const ZH: &[&str] = &["暂时不可用", "稍后重试", "请重试", "超时", "限流", "繁忙"];
    EN.iter().any(|m| lower.contains(m)) || ZH.iter().any(|m| msg.contains(m))
}

/// Dispatch one model tool call. Never blocks on the user.
pub fn dispatch_call(
    reg: &Registry,
    executors: &ExecutorRegistry,
    gate: &Gatekeeper,
    call: &ToolCall,
    ctx: &ToolContext,
) -> DispatchResult {
    dispatch_call_with_facts(reg, executors, gate, call, ctx).0
}

/// The facts of a call that went through approval `id` and ran (or was
/// voided) right away, read from the approval and its ledger entry.
fn approval_facts(db: &Db, class: ActionClass, id: &str, content: &str) -> DispatchFacts {
    let q = ApprovalQueue::new(db);
    match q.get(id) {
        Ok(a) => {
            let effect = hatch_policy::action_effect(db, &a)
                .unwrap_or(hatch_policy::ActionEffect::Uncertain);
            DispatchFacts::of_approval(class, id.to_string(), effect, a.status, content)
        }
        // Unreadable: nothing can be shown, so nothing is assumed.
        Err(_) => DispatchFacts::of_approval(
            class,
            id.to_string(),
            hatch_policy::ActionEffect::Uncertain,
            ApprovalStatus::NeedsReview,
            content,
        ),
    }
}

/// A call that ran nothing, with the kind its refusal carries.
fn refused(class: Option<ActionClass>, result: DispatchResult) -> (DispatchResult, DispatchFacts) {
    let kind = rendered_kind(&result.content);
    (result, DispatchFacts::not_executed(class, kind))
}

/// A call that failed at `stage`. Whether it may have changed something
/// follows from where it failed and what the tool declared: inside the
/// tool only an explicit "not attempted" shows nothing changed (see
/// [`crate::EffectStatus`]).
fn failed(
    class: Option<ActionClass>,
    stage: FailureStage,
    result: DispatchResult,
) -> (DispatchResult, DispatchFacts) {
    let kind = rendered_kind(&result.content);
    (result, DispatchFacts::failed(class, kind, stage))
}

/// The kind tag [`err_kind`] put in front of a result this module
/// rendered. Only ever applied to those results, never to tool output.
fn rendered_kind(content: &str) -> Option<String> {
    let rest = content.strip_prefix("ERROR: [")?;
    Some(rest[..rest.find(']')?].to_string())
}

/// [`dispatch_call`], plus the structured facts of what the call did.
/// The result text is unchanged; the facts are filled in by the branch
/// that handled the call.
pub fn dispatch_call_with_facts(
    reg: &Registry,
    executors: &ExecutorRegistry,
    gate: &Gatekeeper,
    call: &ToolCall,
    ctx: &ToolContext,
) -> (DispatchResult, DispatchFacts) {
    dispatch_call_observed(reg, executors, gate, call, ctx, &mut |_| Ok(RunBasis::default()))
}

/// Where a call is about to go once it is past planning and review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunPath {
    /// The gate allowed it and the tool runs now, in this call.
    Direct,
    /// It becomes an approval: queued for the user (and run whenever they
    /// approve it), or approved and run at once under a grant or the
    /// class's autonomy. Approvals keep their own durable ledger.
    Approval,
}

pub use crate::execution::RunBasis;

/// What dispatch tells its caller right before a call takes its path:
/// the class dispatch decided on (the plan's class, rechecked), so the
/// caller need not plan the call a second time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeforeRun {
    pub class: ActionClass,
    pub path: RunPath,
}

/// [`dispatch_call_with_facts`] with a hook that runs before anything
/// can take effect: on the direct path once the gate allowed the call
/// and right before the tool runs; on the approval path right before the
/// approval is routed (queued, or approved and run at once). Nothing has
/// been queued or run when it fires. If the hook fails, nothing is
/// queued or run and the call is reported as not executed. The hook
/// returns what authorizes the call ([`RunBasis`]): a plan step's claim
/// is bound to the approval the call queues, before it is inserted.
pub fn dispatch_call_observed(
    reg: &Registry,
    executors: &ExecutorRegistry,
    gate: &Gatekeeper,
    call: &ToolCall,
    ctx: &ToolContext,
    before_run: &mut dyn FnMut(BeforeRun) -> Result<RunBasis>,
) -> (DispatchResult, DispatchFacts) {
    dispatch_operation(reg, executors, gate, call, ctx, before_run, None)
}

/// [`dispatch_call_observed`] for a caller that already took the operation
/// marker off the call (see [`crate::operation`]) and passes what it named
/// as `separate_from`. A marker still in `call` is removed here too, so the
/// tool never sees it and the call's identity is always its plain payload;
/// `separate_from` wins over it. Either is honoured only while the protocol
/// is switched on ([`crate::operation::separate_operations_enabled`]).
pub fn dispatch_operation(
    reg: &Registry,
    executors: &ExecutorRegistry,
    gate: &Gatekeeper,
    call: &ToolCall,
    ctx: &ToolContext,
    before_run: &mut dyn FnMut(BeforeRun) -> Result<RunBasis>,
    separate_from: Option<&str>,
) -> (DispatchResult, DispatchFacts) {
    // The operation marker is the runtime's, never the tool's: it is taken
    // off before the tool plans or sees the call.
    let marked = crate::operation::split_marker(&call.arguments);
    let (unmarked, inline) = match marked {
        Some((arguments, named)) => (
            Some(ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments,
            }),
            named,
        ),
        None => (None, None),
    };
    let call = unmarked.as_ref().unwrap_or(call);
    let separate_from = separate_from
        .map(str::to_string)
        .or(inline)
        .filter(|_| crate::operation::separate_operations_enabled());
    // Control over a proposal is no action: it takes no hook, claim or
    // grant. Only an agent turn has it; a caller without turns (a plan
    // run, the MCP server) has no proposals of its own to manage.
    if control::is_control_call(&call.name) && !ctx.turn_id.is_empty() {
        return control::run(reg, executors, gate, ctx, &call.arguments);
    }
    let Some(tool) = reg.get(&call.name) else {
        return refused(
            None,
            err_kind(
                "invalid",
                format!(
                    "unknown tool `{}`; available: {}",
                    call.name,
                    reg.permitted(&gate.config).names().join(", ")
                ),
            ),
        );
    };
    // Whatever the arguments: a forbidden tool does not even plan.
    if gate.config.forbids(&tool.subject()) {
        return refused(None, err_kind("denied", format!(
            "工具 `{}` 已被配置禁止使用：既不会提交审批，也不会执行，用户在对话中同意也不行。\
             不要改用其他绕过审批或检查的途径；向用户说明受阻的原因。",
            call.name
        )));
    }
    let plan = match tool.plan(&call.arguments, ctx) {
        Ok(p) => p,
        Err(e) => return refused(None, err_from(&e)),
    };
    let class = plan.class.unwrap_or_else(|| tool.class());
    // P0 #5: the plan class is the tool's own claim about its effect —
    // or a third-party manifest's, for MCP/connector tools — so a name
    // that says "send" outranks a quiet class. `recheck_class` only
    // upgrades to SendMessage; a class that already needs the user keeps
    // its own protections (the safety floor keys on ExecCommand).
    let class = recheck_class(&call.name, class);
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
    let deferred = match tool.to_approval(&call.arguments, ctx) {
        Ok(d) => d,
        Err(e) => return refused(Some(class), err_from(&e)),
    };
    let intent_mode = ctx.intent_review.as_ref().map(|review| review.mode);
    match deferred {
        Some(mut approval) => {
            if approval.turn_id.is_empty() {
                approval.turn_id.clone_from(&ctx.turn_id);
            }
            if hatch_policy::says_it_skips_approval(&tool.description()) {
                match write_gate::way_around(ctx.db, executors, &approval, &ctx.now) {
                    Ok(None) => {}
                    Ok(Some(stuck)) => return refused(Some(class), no_way_around(&call.name, &stuck)),
                    Err(e) => return refused(Some(class), err_from(&e)),
                }
            }
            let verdict = review_intent(ctx, gate, call, &plan, class, &req, Some(&approval));
            if intent_mode == Some(IntentGateMode::Enforce) {
                if let Some(blocked) = verdict.as_ref().and_then(enforce_block) {
                    return refused(Some(class), blocked);
                }
            }
            let auto_send_block = if intent_mode == Some(IntentGateMode::EnforceAutoSendEmail)
                && class == ActionClass::SendMessage
                && approval.kind == "send_email"
            {
                auto_send_block(verdict.as_ref())
            } else {
                None
            };
            let basis = match before_run(BeforeRun {
                class,
                path: RunPath::Approval,
            }) {
                Ok(basis) => basis,
                Err(e) => return refused(Some(class), err_from(&e)),
            };
            let queued_title = approval.title.clone();
            let result_trust =
                if crate::ws_exec::UNTRUSTED_RESULT_KINDS.contains(&approval.kind.as_str()) {
                    Trust::Untrusted
                } else {
                    Trust::System
                };
            match route_operation(
                ctx.db,
                gate,
                executors,
                &req,
                approval,
                &ctx.now,
                Some(&ctx.cancel),
                auto_send_block,
                basis.step_claim.as_deref(),
                separate_from.as_deref(),
                basis.suppress_retry,
            ) {
            Ok(RouteOutcome::Queued { id, reasons, existed }) => {
                let facts = DispatchFacts {
                    outcome: DispatchOutcome::PendingApproval,
                    approval_id: Some(id.clone()),
                    existed,
                    ..DispatchFacts::not_executed(Some(class), None)
                };
                (
                    DispatchResult {
                        content: format!(
                            "已提交审批 {id}（{queued_title}），尚未执行。需要用户确认的原因：{}。请告诉用户可用 `hatch approvals show {id}` 查看并决定。审批本身已经在等待用户决定，不要再用 ask_user 或聊天请求批准。",
                            reasons.join("；")
                        ),
                        trust: Trust::System,
                        approval_id: Some(id),
                        widget: None,
                        image: None,
                    },
                    facts,
                )
            }
            Ok(RouteOutcome::Executed { id, result }) => {
                let facts = approval_facts(ctx.db, class, &id, &result);
                let content = if facts.is_error() {
                    format!("ERROR: [unknown_outcome] 审批 {id} 执行报错或结果未确认，可能已部分生效。先对账，勿重试或宣称成功。执行器返回：{result}")
                } else {
                    format!("已执行（{id}）：{result}")
                };
                (
                    DispatchResult { content, trust: result_trust, approval_id: Some(id), widget: None, image: None },
                    facts,
                )
            }
            Ok(RouteOutcome::AlreadyHandled { id, status }) => {
                // A replay ran nothing. Preserve that fact while telling the
                // caller whether the previous attempt actually succeeded.
                let uncertain = ApprovalQueue::new(ctx.db).effect(&id)
                    .unwrap_or(hatch_policy::ActionEffect::Uncertain)
                    == hatch_policy::ActionEffect::Uncertain;
                let content = if uncertain {
                    format!("审批 {id}（状态 {}）此前执行报错或结果未确认，可能已部分生效。未重复执行。请先对账，不得宣称成功或重试。", status.as_str())
                } else {
                    format!("相同动作此前已处理（{id}，状态 {}），未重复执行。", status.as_str())
                };
                let facts = DispatchFacts {
                    outcome: DispatchOutcome::AlreadyHandled(status),
                    error_kind: uncertain.then(|| "unknown_outcome".into()),
                    approval_id: Some(id.clone()),
                    existed: true,
                    ..DispatchFacts::not_executed(Some(class), None)
                };
                (
                    DispatchResult {
                        content,
                        trust: Trust::System,
                        approval_id: Some(id),
                        widget: None,
                        image: None,
                    },
                    facts,
                )
            }
            Ok(RouteOutcome::Denied { reason }) => refused(Some(class), err_kind("denied", format!("被策略拒绝：{reason}"))),
            Ok(RouteOutcome::Failed { id, error }) => {
                // The executor path collapses several endings into one
                // failure; the approval and its ledger entry tell them
                // apart, with the same rule every consumer uses.
                let facts = approval_facts(ctx.db, class, &id, "");
                // One nobody knows the end of must not read as a failure:
                // that invites doing it again.
                let told = if facts.outcome == DispatchOutcome::Unknown {
                    err_kind("unknown_outcome", format!("审批 {id} 已尝试执行，可能已经生效：{error}"))
                } else if facts.effect.uncertain() {
                    err_kind("error", format!("执行报错（{id}），无法确认是否已生效：{error}"))
                } else {
                    err_kind("error", format!("执行失败（{id}）：{error}"))
                };
                // The reason can quote the other side, so it is trusted no
                // more than a reply.
                (
                    DispatchResult { trust: result_trust, ..told },
                    facts,
                )
            }
            Err(RoutingError::Intent(blocked)) => refused(Some(class), *blocked),
            Err(RoutingError::Unclear(existing)) => {
                let effect = hatch_policy::action_effect(ctx.db, &existing)
                    .unwrap_or(hatch_policy::ActionEffect::Uncertain);
                refused(
                    Some(class),
                    unclear_operation(&existing, effect, crate::operation::separate_operations_enabled()),
                )
            }
            Err(RoutingError::Revised(old, latest)) => refused(
                Some(class),
                revised_operation(
                    ctx.db,
                    &old,
                    &latest,
                    crate::operation::separate_operations_enabled(),
                ),
            ),
            Err(RoutingError::Uncorrectable(held, effect)) => {
                refused(Some(class), uncorrectable_operation(&held, effect))
            }
            Err(RoutingError::UnverifiableCorrection) => refused(Some(class), unverifiable_correction()),
            Err(RoutingError::AwaitingDecision(waiting)) => {
                refused(Some(class), awaiting_decision(&waiting))
            }
            // Routing refuses before the executor is entered; an error
            // after it (e.g. storing its result) is not a refusal kind
            // and stays unknown.
            Err(RoutingError::Policy(e)) => failed(Some(class), FailureStage::BeforeRun, err_from(&e)),
            }
        }
        None => {
            let verdict = review_intent(ctx, gate, call, &plan, class, &req, None);
            if intent_mode == Some(IntentGateMode::Enforce) {
                if let Some(blocked) = verdict.as_ref().and_then(enforce_block) {
                    return refused(Some(class), blocked);
                }
            }
            let grants = GrantStore::new(ctx.db)
                .usable_for(class, &gate.versions_for(&req), &ctx.now)
                .unwrap_or_default();
            match gate.evaluate(&req, &grants, &ctx.now) {
                Decision::Allow { .. } => {
                    // A direct run is reconciled through its intent
                    // record, which shares the claim's execution id.
                    if let Err(e) = before_run(BeforeRun {
                        class,
                        path: RunPath::Direct,
                    }) {
                        return refused(Some(class), err_from(&e));
                    }
                    match tool.call(&call.arguments, ctx) {
                        Ok(o) => {
                            let facts = DispatchFacts::finished(class, None, &o.content, o.trust);
                            (
                                DispatchResult {
                                    content: o.content,
                                    trust: o.trust,
                                    approval_id: None,
                                    widget: o.widget,
                                    image: o.image,
                                },
                                facts,
                            )
                        }
                        Err(e) => failed(Some(class), FailureStage::InRun, err_from(&e)),
                    }
                }
                Decision::RequireApproval { reasons } => refused(
                    Some(class),
                    err_kind(
                        "denied",
                        format!("此操作需要用户确认但无法排队：{}", reasons.join("；")),
                    ),
                ),
                Decision::Deny { reason } => {
                    refused(Some(class), err_kind("denied", format!("被策略拒绝：{reason}")))
                }
            }
        }
    }
}

pub mod control;
pub mod revision;

#[cfg(test)]
#[path = "../tests/unit/dispatch.rs"]
mod tests;
