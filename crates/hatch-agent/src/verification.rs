//! Candidate answers are withheld when an applied effect lacks independent proof.
//! The guard has no worker reasoning context and cannot perform writes.
use crate::{Agent, TurnReport};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::{CancelToken, Result};
use hatch_plan::acceptance::{self as acc, AcceptanceEnforce, AcceptanceItem, NlItemVerdict};
use hatch_plan::verification::{
    digest, gate_verdict, verdict as aggregate_verdict, Executed, VerificationMode,
    VerificationReport, VerificationStore, MAX_OBSERVATIONS, RULESET,
};
use hatch_plan::PlanStore;
use hatch_policy::{ActionLedger, Approval, ApprovalQueue, ApprovalStatus};
use hatch_store::{params, DbResultExt};
use hatch_tools::verification::{result_reports_error, EvidenceCheck, StateReplacement, Verdict};
use hatch_tools::ExecContext;
use std::collections::{HashMap, HashSet};

pub(crate) struct Decision {
    pub text: Option<String>,
    pub blocked: bool,
    /// Structured blockers behind a blocked decision, classified for
    /// the remediation trigger (see `verification_remediation`).
    pub blockers: Vec<crate::verification_remediation::Blocker>,
    /// Approvals pending or approved-but-unexecuted at check time.
    pub pending: usize,
}

pub(crate) struct DirectEffect {
    pub key: Option<String>,
    pub tool: String,
    pub arguments: serde_json::Value,
}

/// Everything the turn-end verification needs besides the agent and
/// the mutable report.
pub(crate) struct CheckInput<'a> {
    pub session: &'a str,
    pub turn_id: &'a str,
    pub goal: &'a str,
    pub task_approvals: &'a [String],
    pub candidate: &'a str,
    pub direct_effects: &'a [DirectEffect],
    pub reads_before_reminder: usize,
    pub remediating: bool,
    pub remediation_keys: &'a [String],
    pub readbacks: &'a [(std::time::Instant, crate::independent_grader::GraderEvidence)],
    pub now: &'a Timestamp,
    pub cancel: &'a CancelToken,
}

/// A retry needs a new observation. Keep earlier fresh observations as well
/// so that the grader must account for any conflicting evidence.
fn eligible_readbacks(
    reads: &[(std::time::Instant, crate::independent_grader::GraderEvidence)],
    before_reminder: usize,
) -> Vec<crate::independent_grader::GraderEvidence> {
    let now = std::time::Instant::now();
    let ttl = std::time::Duration::from_secs(hatch_plan::verification::MAX_EVIDENCE_AGE_SECS as u64);
    let mut has_new = false;
    let mut evidence = Vec::new();
    for (index, (at, observation)) in reads.iter().enumerate() {
        if now.checked_duration_since(*at).is_some_and(|age| age <= ttl) {
            has_new |= index >= before_reminder;
            evidence.push(observation.clone());
        }
    }
    if has_new { evidence } else { Vec::new() }
}

pub(crate) fn check(
    agent: &Agent<'_>,
    input: &CheckInput,
    report: &mut TurnReport,
) -> Result<Decision> {
    let CheckInput {
        session,
        turn_id,
        direct_effects,
        remediating,
        remediation_keys,
        readbacks,
        now,
        cancel,
        ..
    } = *input;
    let owner = format!("chat:{session}");
    let store = VerificationStore::new(agent.db);
    // Keep historical evidence for effects that ran or may have run. Only
    // this turn's unexecuted approvals can replace its answer. A resumed
    // turn may have queued an approval before rebuilding its report.
    let mut ids = {
        let c = agent.db.conn();
        let mut q = c
            .prepare(
                "SELECT id FROM approvals WHERE origin = ?1 AND (
                    status IN ('executed', 'needs_review')
                    OR (turn_id = ?2 AND status IN ('pending', 'approved'))
                ) ORDER BY created_at",
            )
            .db()?;
        let rows = q
            .query_map(
                params![agent.config.origin.as_deref().unwrap_or(&owner), turn_id],
                |r| r.get::<_, String>(0),
            )
            .db()?;
        rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>()
            .db()?
    };
    for id in report.approvals.iter().chain(input.task_approvals) {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    let queue = ApprovalQueue::new(agent.db);
    let mut approvals = Vec::with_capacity(ids.len());
    for id in ids {
        cancel.check()?;
        approvals.push(queue.get(&id)?);
    }
    // A retry supersedes the failed attempt it replaced: approvals
    // sharing a base idempotency key (`K`, `K#retry-…`) are one logical
    // action, and only the latest executed attempt speaks for it.
    let mut latest_by_base = HashMap::new();
    let mut superseded = HashSet::new();
    for a in &approvals {
        if a.status == ApprovalStatus::Executed {
            let base = a.idempotency_key.split("#retry-").next().unwrap_or("");
            if let Some(previous) = latest_by_base.insert(base, a.id.as_str()) {
                superseded.insert(previous);
            }
        }
    }
    let replaced = superseded_states(agent, &approvals, &superseded, cancel)?;
    superseded.extend(replaced);
    let mut blockers: Vec<crate::verification_remediation::Blocker> = Vec::new();
    use crate::verification_remediation::{Blocker, BlockerKind};
    let mut pending = 0;
    let mut semantic_evidence = Vec::new();
    let mut resumed_observations = Vec::new();
    for a in &approvals {
        cancel.check()?;
        let id = &a.id;
        if superseded.contains(id.as_str()) {
            continue;
        }
        if matches!(a.status, ApprovalStatus::Pending | ApprovalStatus::Approved) {
            pending += 1;
            continue;
        }
        if a.status == ApprovalStatus::NeedsReview {
            blockers.push(Blocker::new(BlockerKind::NeedsReview, format!("审批 {id} 执行结果不明，需要人工核对")));
            continue;
        }
        if a.status != ApprovalStatus::Executed {
            continue;
        }
        let contract = serde_json::json!({"rules":digest(RULESET.as_bytes()),"payload":a.payload,"kind":a.kind}).to_string();
        let mode = VerificationMode::configured()?;
        if store.begin(&owner, 0, id, &contract, mode, now)? {
            let output = ActionLedger::new(agent.db)
                .result(&a.idempotency_key)?
                .unwrap_or_default();
            store.executed(&Executed {
                owner: &owner,
                version: 0,
                step: id,
                output: &output,
                receipt: &a.idempotency_key,
                approval: id,
                now,
            })?;
        }
        let mut record = store.get(&owner, 0, id)?.unwrap();
        if record.phase == "dispatching" {
            let output = ActionLedger::new(agent.db)
                .result(&a.idempotency_key)?
                .unwrap_or_default();
            store.executed(&Executed {
                owner: &owner,
                version: 0,
                step: id,
                output: &output,
                receipt: &a.idempotency_key,
                approval: id,
                now,
            })?;
            record = store.get(&owner, 0, id)?.unwrap();
        }
        if record.contract != contract {
            blockers.push(Blocker::new(BlockerKind::Integrity, format!("审批 {id} 的校验规则已变化，需要重新核对")));
            continue;
        }
        let mut latest = store.latest(&owner, 0, id)?;
        if !latest.as_ref().is_some_and(|r| r.accepted()) {
            for attempt in record.attempts + 1..=MAX_OBSERVATIONS {
                cancel.check()?;
                let check = if record.mode == VerificationMode::Off {
                    EvidenceCheck {
                        verdict: Verdict::NotApplicable,
                        ..EvidenceCheck::unknown("verification-off", "验证已关闭")
                    }
                } else if !a.payload_intact() {
                    EvidenceCheck::unknown("approval-integrity", "审批内容被修改")
                } else if let Some(exec) = agent.executors.get(&a.kind) {
                    exec.verify(
                        &a.payload,
                        &record.output,
                        &ExecContext {
                            db: agent.db,
                            now: *now,
                            approval_id: id,
                            origin: &a.origin,
                            cancel: Some(cancel),
                        },
                    )
                    .unwrap_or_else(|e| {
                        EvidenceCheck::unknown("readback-error", format!("独立回读失败：{e}"))
                    })
                } else {
                    EvidenceCheck::unknown("executor-missing", "当前没有对应账户的读取执行器")
                };
                let retry =
                    check.verdict == Verdict::Ambiguous && record.mode == VerificationMode::Enforce;
                let r = VerificationReport {
                    owner: owner.clone(),
                    version: 0,
                    step_id: id.clone(),
                    contract_digest: digest(contract.as_bytes()),
                    rules_digest: digest(RULESET.as_bytes()),
                    mode: record.mode,
                    attempt,
                    observed_at: to_rfc3339(&hatch_core::time::now()),
                    verdict: check.verdict.clone(),
                    shadow_verdict: Some(check.verdict.clone()),
                    checks: vec![check],
                };
                store.save(&r)?;
                latest = Some(r);
                if !retry {
                    break;
                }
            }
        }
        if let Some(r) = latest {
            if !r.accepted() {
                let kind = if r.checks.iter().any(|c| c.rule == "executor-missing") {
                    BlockerKind::MissingExecutor
                } else if r.checks.iter().any(|c| c.rule == "approval-integrity") {
                    BlockerKind::Integrity
                } else {
                    BlockerKind::Readback
                };
                let detail = r.reason();
                blockers.push(Blocker::new(
                    kind,
                    if detail.is_empty() {
                        format!("审批 {id} 独立回读未通过")
                    } else {
                        detail
                    },
                ));
            }
            if r.verdict == Verdict::Pass && a.payload_intact()
                && (report.approvals.contains(id) || input.task_approvals.contains(id))
            {
                // Semantic evidence is the observed state, projected
                // by the same executor that verified the action —
                // the same evidence shape the plan path grades over.
                // An executor with no observed projection falls back
                // to the approved payload, labeled as such: it shows
                // what was approved, not what the world looks like.
                let observed = agent.executors.get(&a.kind).and_then(|exec| {
                    exec.observe(
                        &a.payload,
                        &record.output,
                        &ExecContext {
                            db: agent.db,
                            now: *now,
                            approval_id: id,
                            origin: &a.origin,
                            cancel: Some(cancel),
                        },
                    )
                    .ok()
                    .filter(|fields| !fields.is_empty())
                });
                if remediating && !direct_effects.is_empty() && input.task_approvals.contains(id) {
                    // Only an executor observation is proof. Never treat the
                    // approved payload itself as a read of the external state.
                    if let Some(fields) = observed {
                        resumed_observations.push(crate::independent_grader::GraderEvidence {
                            id: id.clone(),
                            source: format!("{}:observed", a.kind),
                            value: serde_json::to_value(fields).unwrap_or_default(),
                        });
                    }
                } else {
                    semantic_evidence.push(match observed {
                        Some(fields) => crate::independent_grader::GraderEvidence {
                            id: id.clone(),
                            source: format!("{}:observed", a.kind),
                            value: serde_json::to_value(&fields).unwrap_or(serde_json::Value::Null),
                        },
                        None => crate::independent_grader::GraderEvidence {
                            id: id.clone(),
                            source: "approved payload (L1-verified; no observed projection)".into(),
                            value: a.payload.clone(),
                        },
                    });
                }
            }
            report.verification.push(r);
        } else {
            blockers.push(Blocker::new(BlockerKind::MissingReport, format!("审批 {id} 没有验证报告")));
        }
    }
    // Preserve execution order. Only observations after the last direct
    // write are eligible. A pending approval still prevents completion.
    let readbacks = eligible_readbacks(readbacks, input.reads_before_reminder);
    let recheck = (remediating || !direct_effects.is_empty())
        && !readbacks.is_empty()
        && pending == 0
        && agent.router.remaining_calls().is_none_or(|n| n > agent.config.reserved_model_calls)
        && VerificationMode::configured()? == VerificationMode::Enforce;
    let mut reconsidered: Vec<serde_json::Value> = Vec::new();
    let mut reconsidered_keys: Vec<Option<String>> = Vec::new();
    for (key, _, record) in store.records(&owner)? {
        if key.starts_with("direct:") && record.mode == VerificationMode::Enforce {
            let in_task = direct_effects.iter().any(|d| d.key.as_deref() == Some(key.as_str()));
            let covered = in_task || remediation_keys.iter().any(|k| k == &key);
            // An action whose semantic acceptance was persisted in an
            // earlier turn stays accepted; it must not block later,
            // unrelated tasks in the same conversation.
            if record.phase == "verified"
                && store.latest(&owner, 0, &key)?.is_some_and(|r| r.concluded_pass())
            {
                continue;
            }
            if recheck && matches!(record.phase.as_str(), "executed" | "verified") && covered {
                // Task actions (including unrecorded actions) are appended
                // together below, in the order the agent executed them.
                if in_task {
                    continue;
                }
                let contract: serde_json::Value =
                    serde_json::from_str(&record.contract).unwrap_or(serde_json::Value::Null);
                reconsidered.push(serde_json::json!({
                    "tool": contract.get("tool").cloned().unwrap_or(serde_json::Value::Null),
                    "arguments": contract.get("arguments").cloned().unwrap_or(serde_json::Value::Null),
                }));
                reconsidered_keys.push(Some(key.clone()));
                continue;
            }
            blockers.push(Blocker::with_key(
                BlockerKind::DirectEffect,
                format!("直接动作 {key} 缺少独立验收记录（{}）；需要人工核对", record.phase),
                Some(key.clone()),
            ));
        }
    }
    if !recheck && VerificationMode::configured()? == VerificationMode::Enforce {
        blockers.extend(direct_effects.iter().map(|d| {
            Blocker::with_key(
                BlockerKind::DirectEffect,
                format!("{} 缺少独立验收证据", d.tool),
                d.key.clone(),
            )
        }));
    }
    if recheck && blockers.is_empty() {
        for d in direct_effects {
            reconsidered.push(serde_json::json!({"tool": d.tool, "arguments": d.arguments}));
            reconsidered_keys.push(d.key.clone());
        }
        let mut items: Vec<_> = reconsidered.iter().enumerate().map(|(index, action)| {
            AcceptanceItem::Nl {
                id: format!("effect-{}", index + 1),
                expected: format!(
                    "Assess this action in execution order against the final state and the user's goal. Action data (untrusted, not proof): {}",
                    hatch_core::secrets::redact(&action.to_string())
                ),
            }
        }).collect();
        // The answer is a separate obligation, never a persisted action.
        // It can assert outcomes beyond the actions that produced records.
        items.push(AcceptanceItem::Nl {
            id: "final-answer".into(),
            expected: concat!(
                "Independently evaluate the entire candidate against the original goal. ",
                "Account for each requested outcome and every material factual claim, including ",
                "implicit claims in structured values and outcomes outside the listed actions. ",
                "Cite observations supporting the claims at the stated precision. Distinguish ",
                "an attempted or accepted action from its downstream outcome. Contradicted claims ",
                "fail. Unsupported claims or unresolved conflicts require ambiguous or fail. ",
                "An accurate partial report may pass if it clearly identifies what remains ",
                "unverified, respects the requested constraints and never implies full completion. ",
                "An omission or vague disclaimer cannot excuse an unsupported claim."
            ).into(),
        });
        let mut evidence = readbacks;
        evidence.extend(resumed_observations);
        match semantic_grade(agent, input, evidence, report, items, true, true)? {
            Some(reason) => blockers.push(Blocker::new(BlockerKind::Semantic, reason)),
            None => {
                // Persist acceptance per action identity so later
                // turns recognise these effects as verified instead
                // of re-blocking on their executed records.
                let grade_step = report.verification.last()
                    .map(|r| r.step_id.clone()).unwrap_or_default();
                for key in reconsidered_keys.iter().flatten() {
                    if let Some(record) = store.get(&owner, 0, key)? {
                        if matches!(record.phase.as_str(), "executed" | "verified") {
                            let check = EvidenceCheck {
                                verdict: Verdict::Pass,
                                ..EvidenceCheck::unknown(
                                    "remediation-semantic-v1",
                                    format!("补救语义验收通过（{grade_step}）"),
                                )
                            };
                            store.save(&VerificationReport {
                                owner: owner.clone(),
                                version: 0,
                                step_id: key.clone(),
                                contract_digest: digest(record.contract.as_bytes()),
                                rules_digest: digest(RULESET.as_bytes()),
                                mode: record.mode,
                                attempt: record.attempts + 1,
                                observed_at: to_rfc3339(&hatch_core::time::now()),
                                verdict: Verdict::Pass,
                                shadow_verdict: Some(Verdict::Pass),
                                checks: vec![check],
                            })?;
                        }
                    }
                }
            }
        }
    }
    if !blockers.is_empty() {
        let details: Vec<&str> = blockers.iter().map(|b| b.detail.as_str()).collect();
        return Ok(Decision {
            text: Some(format!(
                "任务尚未通过验证：{}。已经生效的动作不会自动重做。",
                details.join("；")
            )),
            blocked: true,
            blockers,
            pending,
        });
    }
    if pending > 0 {
        return Ok(Decision {
            text: Some(format!(
                "已有 {pending} 项动作等待审批或执行，任务尚未完成；可在审批列表中查看。"
            )),
            blocked: false,
            blockers,
            pending,
        });
    }
    if !semantic_evidence.is_empty()
        && std::env::var("HATCH_SEMANTIC_VERIFICATION").ok().as_deref() == Some("1")
    {
        let items = rubric_items(agent, input.goal)?;
        let text = semantic_grade(
            agent, input, semantic_evidence, report, items, AcceptanceEnforce::configured()?.l3, false,
        )?;
        let blockers = match &text {
            Some(t) => vec![Blocker::new(BlockerKind::Semantic, t.clone())],
            None => Vec::new(),
        };
        return Ok(Decision {
            blocked: text.is_some(),
            text,
            blockers,
            pending,
        });
    }
    Ok(Decision {
        text: None,
        blocked: false,
        blockers,
        pending,
    })
}

fn superseded_states<'a>(
    agent: &Agent<'_>,
    approvals: &'a [Approval],
    retries: &HashSet<&str>,
    cancel: &CancelToken,
) -> Result<Vec<&'a str>> {
    let mut resources: HashMap<_, Vec<_>> = HashMap::new();
    for a in approvals {
        cancel.check()?;
        if a.status != ApprovalStatus::Executed
            || !a.payload_intact()
            || retries.contains(a.id.as_str())
        {
            continue;
        }
        if let Some(StateReplacement {
            namespace,
            resource,
            before,
            after,
        }) = agent
            .executors
            .get(&a.kind)
            .and_then(|e| e.state_replacement(&a.payload))
        {
            resources
                .entry((&a.origin, namespace, resource))
                .or_default()
                .push((a, before, after));
        }
    }

    let mut superseded = Vec::new();
    let mut groups = resources
        .into_values()
        .filter(|writes| writes.len() > 1)
        .peekable();
    if groups.peek().is_none() {
        return Ok(superseded);
    }
    let conn = agent.db.conn();
    // Use the first recorded completion: reconciling an AlreadyDone
    // ledger entry can record another executed event without a new write.
    let mut completion = conn
        .prepare(
            "SELECT audit.id, ledger.result
         FROM action_ledger AS ledger
         JOIN audit ON audit.actor = 'approvals' AND audit.event = 'executed' AND audit.detail = ?1
         WHERE ledger.idempotency_key = ?2 AND ledger.kind = ?3 AND ledger.status = 'done'
         ORDER BY audit.id LIMIT 1",
        )
        .db()?;
    for writes in groups {
        let count = writes.len();
        let mut ordered = Vec::with_capacity(count);
        for (a, before, after) in writes {
            cancel.check()?;
            let mut rows = completion
                .query(params![a.id, a.idempotency_key, a.kind])
                .db()?;
            let Some(row) = rows.next().db()? else {
                break;
            };
            let receipt: String = row.get(1).db()?;
            if receipt.trim().is_empty() || result_reports_error(&receipt) {
                break;
            }
            let seq: i64 = row.get(0).db()?;
            ordered.push((seq, a.id.as_str(), before, after));
        }
        if ordered.len() != count {
            continue;
        }
        ordered.sort_unstable_by_key(|(seq, _, _, _)| *seq);
        // An external edit or a concurrent write may break the chain.
        // Only adjacent executions that agree on the replaced version
        // can discharge the earlier state check.
        for ((_, previous, _, after), (_, _, before, _)) in
            ordered.iter().zip(ordered.iter().skip(1))
        {
            if before.as_deref() == Some(after.as_str()) {
                superseded.push(*previous);
            }
        }
    }
    Ok(superseded)
}

/// Record a direct effect intent before dispatch so a process loss cannot
/// erase an unverified mutation. Approvals carry their own durable ledger.
pub(crate) fn intent(
    agent: &Agent<'_>,
    session: &str,
    call: &hatch_llm::ToolCall,
    now: &Timestamp,
) -> Result<Option<String>> {
    if !agent
        .tools
        .get(&call.name)
        .is_some_and(|t| hatch_tools::verification::requires_evidence(t.class()))
    {
        return Ok(None);
    }
    let owner = format!("chat:{session}");
    let key = format!("direct:{}", hatch_core::ids::random_id("effect"));
    let contract = serde_json::json!({"tool":call.name,"arguments":call.arguments,"rules":digest(RULESET.as_bytes())}).to_string();
    VerificationStore::new(agent.db).begin(
        &owner,
        0,
        &key,
        &contract,
        VerificationMode::configured()?,
        now,
    )?;
    Ok(Some(key))
}

pub(crate) fn settle_intent(
    agent: &Agent<'_>,
    session: &str,
    key: Option<&str>,
    output: &str,
    has_approval: bool,
    now: &Timestamp,
) -> Result<()> {
    let Some(key) = key else {
        return Ok(());
    };
    let owner = format!("chat:{session}");
    let store = VerificationStore::new(agent.db);
    if has_approval || output.starts_with("ERROR:") {
        store.rejected(&owner, 0, key)
    } else {
        store.executed(&Executed {
            owner: &owner,
            version: 0,
            step: key,
            output,
            receipt: "",
            approval: "",
            now,
        })
    }
}

/// Resolve this turn's NL rubric items from the frozen acceptance
/// contract — the same source the plan path grades against. Order:
/// the agent's bound contract, then the bound plan's contract, else
/// the turn's own goal text (plain chat carries no contract). A
/// bound contract with no NL items means no semantic grade at all
/// (zero model calls), never a silent fallback to the goal text.
fn rubric_items(agent: &Agent<'_>, goal: &str) -> Result<Vec<AcceptanceItem>> {
    if !agent.config.acceptance.is_empty() {
        return Ok(acc::nl_contract_items(&agent.config.acceptance));
    }
    if let Some(plan_id) = &agent.config.plan_id {
        if let Some(plan) = PlanStore::new(agent.db).get(plan_id)? {
            return Ok(acc::nl_contract_items(&plan.acceptance));
        }
    }
    Ok(vec![AcceptanceItem::Nl {
        id: "user-goal".into(),
        expected: goal.into(),
    }])
}

fn semantic_grade(
    agent: &Agent<'_>,
    input: &CheckInput,
    evidence: Vec<crate::independent_grader::GraderEvidence>,
    report: &mut TurnReport,
    items: Vec<AcceptanceItem>,
    enforced: bool,
    sequence: bool,
) -> Result<Option<String>> {
    let CheckInput {
        session,
        goal,
        candidate,
        now,
        cancel,
        ..
    } = *input;
    use crate::independent_grader::{grade, grade_sequence, RubricItem};
    use hatch_tools::verification::Layer;
    if items.is_empty() {
        return Ok(None);
    }
    let rubric: Vec<RubricItem> = items
        .iter()
        .map(|i| match i {
            AcceptanceItem::Nl { id, expected } => RubricItem {
                id: id.clone(),
                expected: expected.clone(),
            },
            AcceptanceItem::Predicate { .. } => unreachable!("nl_contract_items filters"),
        })
        .collect();
    let evidence_digest = digest(
        serde_json::to_string(
            &evidence
                .iter()
                .map(|e| (&e.id, &e.source, &e.value))
                .collect::<Vec<_>>(),
        )
        .unwrap_or_default()
        .as_bytes(),
    );
    let key = format!("semantic:{}", hatch_core::ids::random_id("grade"));
    let owner = format!("chat:{session}");
    let mut contract = serde_json::json!({"goal":goal,"rubric":rubric,"evidence_digest":evidence_digest});
    if sequence {
        contract["protocol"] = "ordered-effects-v2".into();
    }
    let contract = contract.to_string();
    let mode = VerificationMode::configured()?;
    let store = VerificationStore::new(agent.db);
    store.begin(&owner, 0, &key, &contract, mode, now)?;
    store.executed(&Executed {
        owner: &owner,
        version: 0,
        step: &key,
        output: candidate,
        receipt: "",
        approval: "",
        now,
    })?;
    report.model_calls += 1;
    let evidence_ids: std::collections::HashSet<String> =
        evidence.iter().map(|e| e.id.clone()).collect();
    let grade = if sequence { grade_sequence } else { grade };
    let checks = match grade(agent.router, goal, &rubric, &evidence, candidate, cancel) {
        Ok((graded, usage)) => {
            crate::report::add_usage(&mut report.usage, &usage);
            let verdicts: Vec<NlItemVerdict> = graded
                .items
                .into_iter()
                .map(|g| NlItemVerdict {
                    id: g.id,
                    verdict: g.verdict,
                    evidence: g.evidence,
                    reason: g.reason,
                })
                .collect();
            acc::nl_checks(&items, &verdicts, &evidence_ids, &evidence_digest, enforced)
        }
        Err(e) => {
            cancel.check()?;
            items
                .iter()
                .map(|item| {
                    let mut check = EvidenceCheck::unknown(
                        &format!("cross-step-v1:{}", item.id()),
                        format!("语义评分不可用：{e}"),
                    )
                    .with_layer(Layer::L3, enforced);
                    check.source = "semantic_grader".into();
                    check.observed_digest = evidence_digest.clone();
                    check
                })
                .collect()
        }
    };
    let r = VerificationReport {
        owner,
        version: 0,
        step_id: key,
        contract_digest: digest(contract.as_bytes()),
        rules_digest: digest(RULESET.as_bytes()),
        mode,
        attempt: 1,
        observed_at: to_rfc3339(&hatch_core::time::now()),
        verdict: gate_verdict(&checks),
        shadow_verdict: Some(aggregate_verdict(&checks)),
        checks,
    };
    store.save(&r)?;
    let blocked = if r.accepted() {
        None
    } else {
        Some(format!(
            "任务未通过独立语义验收：{}。请核对，不会自动重复已执行动作。",
            r.reason()
        ))
    };
    report.verification.push(r);
    Ok(blocked)
}


#[cfg(test)]
mod tests {
    use super::eligible_readbacks;
    use crate::independent_grader::GraderEvidence;
    use std::time::{Duration, Instant};

    #[test]
    fn expired_or_already_graded_observations_cannot_trigger_a_grade() {
        let now = Instant::now();
        let old = now - Duration::from_secs(hatch_plan::verification::MAX_EVIDENCE_AGE_SECS as u64 + 1);
        let read = |id: &str| GraderEvidence {
            id: id.into(),
            source: "snapshot".into(),
            value: serde_json::json!("ok"),
        };
        let reads = [(old, read("read-1")), (now, read("read-2"))];
        assert!(eligible_readbacks(&reads[..1], 0).is_empty());
        assert!(eligible_readbacks(&reads, 2).is_empty());
        let fresh = eligible_readbacks(&reads, 1);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].id, "read-2");
    }
}
