//! The single path from "the assistant wants to do X" to "X happened".
//!
//! ```text
//! tool call ─► plan ─► Gatekeeper ─┬─ Deny ───────────────► error back to the model
//!                                  ├─ RequireApproval ────► approval queue (pending) ─► user decides later
//!                                  └─ Allow ─┬─ read/memory tool ─► Tool::call
//!                                            └─ external effect ─► approval (auto-approved, audited) ─► executor
//! ```

use crate::executors::{execute_approved_with, ExecOutcome, ExecutorRegistry};
use crate::intent::{
    action_digest, intent_digest, project_fields, rules_digest, run_judge, Counterfactual,
    IntentGateMode, IntentJudgeInput, IntentVerdictStore, PreparedActionView, VerdictRecord,
};
use crate::tool::{ImageAttachment, PlannedAction, Registry, ToolContext};
use hatch_core::time::Timestamp;
use hatch_core::{CancelToken, Error, Result, Trust};
use hatch_llm::ToolCall;
use hatch_memory::People;
use hatch_policy::{
    floor_reading, recheck_class, ActionClass, ActionLedger, ActionRequest, ApprovalQueue,
    ApprovalStatus, Decision, FloorReading, Gatekeeper, GrantStore, NewApproval, SubmitOutcome,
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
            let retryable = existing.status == ApprovalStatus::Executed
                && crate::verification::result_reports_error(&existing.note);
            if !retryable {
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
    route_action_after_review(db, gate, executors, req, approval, now, cancel, None)
        .map_err(|error| match error {
            RoutingError::Policy(error) => error,
            RoutingError::Intent(result) => Error::Denied(result.content),
        })
}

enum RoutingError {
    Policy(Error),
    Intent(DispatchResult),
}

impl From<Error> for RoutingError {
    fn from(error: Error) -> Self {
        Self::Policy(error)
    }
}

/// Validate an explicit `payload.corrects` link declared by the model.
/// When valid, attach this approval to the prior approval's `#retry-` chain
/// and annotate the preview so the user sees the correction relationship.
/// When invalid, strip the link and record an audit entry.
fn link_correction(
    db: &Db,
    executors: &ExecutorRegistry,
    q: &ApprovalQueue<'_>,
    approval: &mut NewApproval,
) -> Result<()> {
    let Some(raw) = approval
        .payload
        .get(crate::verification::PAYLOAD_CORRECTS_KEY)
        .cloned()
    else {
        return Ok(());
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
        )?;
        Ok(())
    };
    if raw_id.is_empty() {
        return reject(approval, "empty_id");
    }
    let prior = match q.get(raw_id) {
        Ok(prior) => prior,
        Err(Error::NotFound(_)) => return reject(approval, "not_found"),
        Err(error) => return Err(error),
    };
    if prior.origin != approval.origin {
        return reject(approval, "origin_mismatch");
    }
    if prior.kind != approval.kind {
        return reject(approval, "kind_mismatch");
    }
    if prior.status != ApprovalStatus::Executed {
        return reject(approval, "not_executed");
    }
    if !prior.payload_intact() {
        return reject(approval, "payload_tampered");
    }
    let targets_match = executors.get(&approval.kind).is_some_and(|exec| {
        matches!(
            (
                exec.correction_target(&prior.payload),
                exec.correction_target(&approval.payload),
            ),
            (Some(a), Some(b)) if a == b
        )
    });
    if !targets_match {
        return reject(approval, "target_mismatch");
    }
    let receipt = ActionLedger::new(db)
        .result(&prior.idempotency_key)?
        .unwrap_or_default();
    if receipt.trim().is_empty() || !crate::verification::result_reports_error(&receipt) {
        return reject(approval, "prior_not_errored");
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
    approval.idempotency_key = format!("{base}#retry-{suffix}");
    // The link is only as good as the user's check of it: show what the
    // failed call was, not just its ID.
    approval.preview.push_str(&format!(
        "\n\n纠正此前执行报错的审批：{}（{}）\n原请求：{}",
        prior.id,
        prior.title,
        prior.preview.replace('\n', "；")
    ));
    Ok(())
}

/// Intent review can outlive a tool's trust epoch. Check the exact request
/// and payload against the stored version under the write lock, both before
/// grant selection (which can revoke conflicts) and before queue insertion.
/// Neither the judge nor the executor runs inside these transactions.
fn with_current_submission<T>(
    db: &Db,
    req: &ActionRequest,
    approval: &NewApproval,
    write: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if approval.kind != "mcp_call" {
        return write();
    }
    let field = |key: &str| {
        approval.payload.get(key).and_then(serde_json::Value::as_str)
            .ok_or_else(|| Error::Invalid(format!("mcp_call payload missing {key}")))
    };
    let server = field("server")?;
    let tool = field("tool")?;
    let version = field(crate::executors::PAYLOAD_VERSION_KEY)?;
    let subject = hatch_policy::tool_subject(&hatch_policy::mcp_target(server, tool));
    if req.versions.get(&subject).map(String::as_str) != Some(version) {
        return Err(Error::Denied("MCP 请求与审批的工具版本不一致，未提交审批".into()));
    }
    db.transaction(|_| {
        hatch_policy::grants::require_mcp_version(db, server, tool, version)?;
        write()
    })
}

#[allow(clippy::too_many_arguments)]
fn route_action_after_review(
    db: &Db,
    gate: &Gatekeeper,
    executors: &ExecutorRegistry,
    req: &ActionRequest,
    mut approval: NewApproval,
    now: &Timestamp,
    cancel: Option<&CancelToken>,
    auto_send_block: Option<DispatchResult>,
) -> std::result::Result<RouteOutcome, RoutingError> {
    let q = ApprovalQueue::new(db);
    link_correction(db, executors, &q, &mut approval)?;
    // An approval a newer proposal superseded no longer holds its action:
    // proposing it again (the user went back to it) takes the next
    // revision key, so an identical re-proposal still finds that one.
    let base_key = approval.idempotency_key.clone();
    let mut revision = 1;
    while q
        .by_key(&approval.idempotency_key)?
        .is_some_and(|a| a.superseded_by().is_some())
    {
        revision += 1;
        approval.idempotency_key = format!("{base_key}#rev-{revision}");
    }
    if let Some(existing) = q.by_key(&approval.idempotency_key)? {
        // An execution that completed but reported an in-band error
        // (e.g. an MCP `isError` result) definitively did not take
        // effect, so an identical re-submission is a legitimate retry,
        // not a duplicate. Give it a distinct key and route it fresh.
        // `Failed` stays handled: its outcome may be ambiguous.
        let retryable = existing.status == ApprovalStatus::Executed
            && crate::verification::result_reports_error(&existing.note);
        if !retryable {
            return Ok(match existing.status {
                ApprovalStatus::Pending => RouteOutcome::Queued {
                    id: existing.id,
                    reasons: existing.reasons,
                    existed: true,
                },
                s => RouteOutcome::AlreadyHandled {
                    id: existing.id,
                    status: s,
                },
            });
        }
        approval.idempotency_key = format!(
            "{}#retry-{}",
            approval.idempotency_key,
            hatch_core::ids::random_id("r")
        );
    }
    let class = req.class.unwrap_or(approval.class);
    // Grants bound to another version of the policy or tool are void.
    let versions = gate.versions_for(req);
    let grants = with_current_submission(db, req, &approval, || {
        GrantStore::new(db).usable_for(class, &versions, now)
    })?;
    let submit = |a: &NewApproval| with_current_submission(db, req, a, || q.submit(a, now));
    let decision = apply_floor(class, req, gate.evaluate(req, &grants, now));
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
            approval.reasons = reasons.clone();
            let out = submit(&approval)?;
            Ok(RouteOutcome::Queued {
                id: out.id().to_string(),
                reasons,
                existed: matches!(out, SubmitOutcome::Existing(..)),
            })
        }
        Decision::Allow { grant, .. } => {
            // Check the actual dispatch decision after reviewing. A grant
            // removed in the meantime takes the ordinary approval route.
            if let (Some(_), Some(blocked)) = (&grant, auto_send_block) {
                return Err(RoutingError::Intent(blocked));
            }
            // Use the grant atomically before anything is approved: if it
            // was used up, revoked or bound to another version meanwhile,
            // the action goes to the user instead of running.
            if let Some(g) = &grant {
                if !GrantStore::new(db).consume_under(g, &versions, now)? {
                    let reasons = vec![format!("常设授权 {g} 在使用时已失效或已用完，此动作需要你确认")];
                    approval.reasons = reasons.clone();
                    let out = submit(&approval)?;
                    return Ok(RouteOutcome::Queued {
                        id: out.id().to_string(),
                        reasons,
                        existed: matches!(out, SubmitOutcome::Existing(..)),
                    });
                }
            }
            let why = match &grant {
                Some(g) => format!("自动执行：符合常设授权 {g}"),
                None => "自动执行：该类动作的自主度允许".to_string(),
            };
            approval.reasons = vec![why.clone()];
            let id = with_current_submission(db, req, &approval, || {
                let id = q.submit(&approval, now)?.id().to_string();
                q.decide(&id, true, &why, now)?;
                Ok(id)
            })?;
            Ok(
                match execute_approved_with(db, executors, &id, now, cancel)? {
                    ExecOutcome::Executed(r) | ExecOutcome::AlreadyDone(r) => {
                        RouteOutcome::Executed { id, result: r }
                    }
                    ExecOutcome::Ambiguous(e)
                    | ExecOutcome::Failed(e)
                    | ExecOutcome::Invalidated(e) => RouteOutcome::Failed { id, error: e },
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
        "unknown_outcome" => "。结果未知：不要自动重试，等待人工对账。",
        "transient" => "。临时故障：同一调用稍后重试通常就能成功，先重试再下结论；连续多次仍失败再向用户说明。",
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
    let Some(tool) = reg.get(&call.name) else {
        return err_kind(
            "invalid",
            format!(
                "unknown tool `{}`; available: {}",
                call.name,
                reg.names().join(", ")
            ),
        );
    };
    let plan = match tool.plan(&call.arguments, ctx) {
        Ok(p) => p,
        Err(e) => return err_from(&e),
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
        Err(e) => return err_from(&e),
    };
    let intent_mode = ctx.intent_review.as_ref().map(|review| review.mode);
    match deferred {
        Some(mut approval) => {
            if approval.turn_id.is_empty() {
                approval.turn_id.clone_from(&ctx.turn_id);
            }
            let verdict = review_intent(ctx, gate, call, &plan, class, &req, Some(&approval));
            if intent_mode == Some(IntentGateMode::Enforce) {
                if let Some(blocked) = verdict.as_ref().and_then(enforce_block) {
                    return blocked;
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
            let queued_title = approval.title.clone();
            let result_trust =
                if crate::ws_exec::UNTRUSTED_RESULT_KINDS.contains(&approval.kind.as_str()) {
                    Trust::Untrusted
                } else {
                    Trust::System
                };
            match route_action_after_review(
                ctx.db, gate, executors, &req, approval, &ctx.now, Some(&ctx.cancel), auto_send_block,
            ) {
            Ok(RouteOutcome::Queued { id, reasons, .. }) => DispatchResult {
                content: format!(
                    "已提交审批 {id}（{queued_title}），尚未执行。需要用户确认的原因：{}。请告诉用户可用 `hatch approvals show {id}` 查看并批准。",
                    reasons.join("；")
                ),
                trust: Trust::System,
                approval_id: Some(id),
                widget: None,
                image: None,
            },
            Ok(RouteOutcome::Executed { id, result }) => {
                DispatchResult { content: format!("已执行（{id}）：{result}"), trust: result_trust, approval_id: Some(id), widget: None, image: None }
            }
            Ok(RouteOutcome::AlreadyHandled { id, status }) => DispatchResult {
                content: format!("相同动作此前已处理（{id}，状态 {}），未重复执行。", status.as_str()),
                trust: Trust::System,
                approval_id: Some(id),
                widget: None,
                image: None,
            },
            Ok(RouteOutcome::Denied { reason }) => err_kind("denied", format!("被策略拒绝：{reason}")),
            Ok(RouteOutcome::Failed { id, error }) => err_kind("error", format!("执行失败（{id}）：{error}")),
            Err(RoutingError::Intent(blocked)) => blocked,
            Err(RoutingError::Policy(e)) => err_from(&e),
            }
        }
        None => {
            let verdict = review_intent(ctx, gate, call, &plan, class, &req, None);
            if intent_mode == Some(IntentGateMode::Enforce) {
                if let Some(blocked) = verdict.as_ref().and_then(enforce_block) {
                    return blocked;
                }
            }
            let grants = GrantStore::new(ctx.db)
                .usable_for(class, &gate.versions_for(&req), &ctx.now)
                .unwrap_or_default();
            match gate.evaluate(&req, &grants, &ctx.now) {
                Decision::Allow { .. } => match tool.call(&call.arguments, ctx) {
                    Ok(o) => DispatchResult {
                        content: o.content,
                        trust: o.trust,
                        approval_id: None,
                        widget: o.widget,
                        image: o.image,
                    },
                    Err(e) => err_from(&e),
                },
                Decision::RequireApproval { reasons } => err_kind(
                    "denied",
                    format!("此操作需要用户确认但无法排队：{}", reasons.join("；")),
                ),
                Decision::Deny { reason } => err_kind("denied", format!("被策略拒绝：{reason}")),
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/dispatch.rs"]
mod tests;
