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
    /// Set only together with `blocked`: the task's effects failed, and the
    /// independent grader verified the candidate as an accurate,
    /// evidence-backed report of that failure. The task is not successful,
    /// but the candidate (not a generic block message) may be delivered.
    /// Holds the grader's failure summary.
    pub verified_failure: Option<String>,
}

/// Rubric id of the candidate-answer obligation in ordered-effect grading.
const FINAL_ANSWER_ITEM: &str = "final-answer";

/// Rule of the per-effect report persisted when independent semantic grading
/// accepted the effect (verdict Pass).
pub(crate) const SEMANTIC_PASS_RULE: &str = "remediation-semantic-v1";
/// Rule of the per-effect report persisted when independent semantic grading
/// verified the task's failure report (verdict Fail). A terminal state: the
/// effect is not successful, but it is settled and must not re-block later,
/// unrelated turns or be resumed for re-grading.
pub(crate) const VERIFIED_FAILURE_RULE: &str = "verified-failure-v1";

/// Whether `r` records a terminal semantic conclusion for its effect:
/// verified success (Pass) or verified failure (Fail). Unverified effects
/// and any other Fail stay open.
pub(crate) fn semantically_concluded(r: &VerificationReport) -> bool {
    let has = |rule: &str| r.checks.iter().any(|c| c.rule == rule);
    (r.verdict == Verdict::Pass && has(SEMANTIC_PASS_RULE))
        || (r.verdict == Verdict::Fail && has(VERIFIED_FAILURE_RULE))
}

/// Result of one independent semantic grade.
struct SemanticGrade {
    /// Block message when the grade was not accepted.
    blocked: Option<String>,
    /// Failure summary when the grade is a verified failure (see
    /// [`is_verified_failure`]).
    verified_failure: Option<String>,
    /// Final per-item verdicts by rubric id (`effect-N`, `final-answer`),
    /// after evidence validation. Empty when no grade was produced.
    item_verdicts: HashMap<String, Verdict>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct DirectEffect {
    pub key: Option<String>,
    pub tool: String,
    pub arguments: serde_json::Value,
    pub output: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum TaskEffect {
    Direct(DirectEffect),
    Approval(String),
}

/// Everything the turn-end verification needs besides the agent and
/// the mutable report.
pub(crate) struct CheckInput<'a> {
    pub session: &'a str,
    pub turn_id: &'a str,
    pub goal: &'a str,
    pub task_approvals: &'a [String],
    pub candidate: &'a str,
    pub task_effects: &'a [TaskEffect],
    pub reads_before_reminder: usize,
    pub remediating: bool,
    pub remediation_keys: &'a [String],
    pub prior_readbacks: &'a [(std::time::Instant, crate::independent_grader::GraderEvidence)],
    pub readbacks: &'a [(std::time::Instant, crate::independent_grader::GraderEvidence)],
    pub now: &'a Timestamp,
    pub cancel: &'a CancelToken,
}

/// Pre-write observations kept for grading. Constraint sources (rules,
/// policies, shipping terms) are usually read first and form inputs
/// last, so recency alone drops exactly the evidence a final answer's
/// compliance claims rest on. Selection therefore never prefers recent
/// reads over early ones: past the count bound the middle of the run is
/// dropped, and under byte pressure every read shrinks together.
const MAX_PRIOR_READBACKS: usize = 24;
/// Reads at the start of the run kept when the count bound applies; the
/// rest of the bound goes to the most recent reads.
const EARLY_PRIOR_READBACKS: usize = 8;
const MAX_EXEC_OUTPUT_CHARS: usize = 2048;
const MAX_PRIOR_READ_CHARS: usize = 2048;
/// Shared character budget for all pre-write observations, split so
/// short reads keep their full text and long ones share the rest.
const MAX_PRIOR_READ_TOTAL_CHARS: usize = 24 * 1024;
/// Payload pressure never cuts a read below this; a read that cannot get
/// this much room is dropped rather than kept as an unreadable fragment.
const MIN_CLIPPED_PRIOR_READ_CHARS: usize = 256;

/// Fit the (already bounded) pre-write observations into the grader's
/// payload limit next to the required evidence. When they do not all fit,
/// every read is shrunk toward one shared cap, short ones kept whole,
/// instead of dropping the oldest. Only when even every read cut to
/// [`MIN_CLIPPED_PRIOR_READ_CHARS`] does not fit are reads dropped, from
/// the middle of the run. Required evidence is never touched.
fn fit_prior_readbacks(
    prior: Vec<crate::independent_grader::GraderEvidence>,
    goal: &str,
    items: &[AcceptanceItem],
    required_evidence: &[crate::independent_grader::GraderEvidence],
    candidate: &str,
) -> Vec<crate::independent_grader::GraderEvidence> {
    if prior.is_empty() {
        return prior;
    }
    let rubric: Vec<crate::independent_grader::RubricItem> = items
        .iter()
        .map(|i| match i {
            AcceptanceItem::Nl { id, expected } => crate::independent_grader::RubricItem {
                id: id.clone(),
                expected: expected.clone(),
            },
            AcceptanceItem::Predicate { .. } => unreachable!("recheck builds Nl items only"),
        })
        .collect();
    let fits = |kept: &[crate::independent_grader::GraderEvidence]| -> bool {
        let mut combined = kept.to_vec();
        combined.extend(required_evidence.iter().cloned());
        crate::independent_grader::payload_text(goal, &rubric, &combined, candidate).len()
            <= crate::independent_grader::MAX_PAYLOAD_BYTES
    };
    let renumber = |mut kept: Vec<crate::independent_grader::GraderEvidence>| {
        for (index, obs) in kept.iter_mut().enumerate() {
            obs.id = format!("pre-read-{}", index + 1);
        }
        kept
    };
    let prior = renumber(prior);
    if fits(&prior) {
        return prior;
    }
    if !fits(&[]) {
        return Vec::new();
    }
    // Every text read shrinks toward one shared cap, never below the floor;
    // a read already within its cap (or the floor) stays whole.
    let shrink = |pool: &[crate::independent_grader::GraderEvidence], total: usize| {
        let lengths: Vec<usize> = pool
            .iter()
            .map(|o| o.value.as_str().map_or(0, |t| t.chars().count()))
            .collect();
        let caps = share_char_budget(&lengths, total, usize::MAX);
        let kept = pool
            .iter()
            .zip(caps)
            .map(|(obs, cap)| {
                let mut obs = obs.clone();
                if let Some(text) = obs.value.as_str() {
                    let clipped = clip_head_tail(text, cap.max(MIN_CLIPPED_PRIOR_READ_CHARS));
                    obs.value = serde_json::Value::String(clipped);
                }
                obs
            })
            .collect();
        renumber(kept)
    };
    // When even the floor does not fit, drop from the middle of the run so
    // the earliest and the latest reads survive longest.
    let mut pool = prior;
    while !pool.is_empty() && !fits(&shrink(&pool, 0)) {
        pool.remove(pool.len() / 2);
    }
    if pool.is_empty() {
        return pool;
    }
    // Largest shared budget that fits.
    let (mut lo, mut hi) = (0usize, pool.iter().map(|o| o.value.as_str().map_or(0, |t| t.chars().count())).sum::<usize>());
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        if fits(&shrink(&pool, mid)) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    shrink(&pool, lo)
}

struct ReconsideredEffect {
    tool: String,
    arguments: serde_json::Value,
    status: String,
    output: String,
    key: Option<String>,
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

/// Optional pre-write baseline observations still within the evidence TTL.
/// Never triggers grading on its own.
fn fresh_prior_readbacks(
    reads: &[(std::time::Instant, crate::independent_grader::GraderEvidence)],
) -> Vec<crate::independent_grader::GraderEvidence> {
    let now = std::time::Instant::now();
    let ttl = std::time::Duration::from_secs(hatch_plan::verification::MAX_EVIDENCE_AGE_SECS as u64);
    reads
        .iter()
        .filter(|(at, _)| now.checked_duration_since(*at).is_some_and(|age| age <= ttl))
        .map(|(_, observation)| observation.clone())
        .collect()
}

/// Bound every pre-write observation of the task (carried-over baseline
/// reads and readbacks demoted by a later write alike), in chronological
/// order: past [`MAX_PRIOR_READBACKS`] the earliest
/// [`EARLY_PRIOR_READBACKS`] and the most recent ones are kept, then all
/// kept reads share [`MAX_PRIOR_READ_TOTAL_CHARS`].
fn bound_prior_readbacks(
    mut observations: Vec<crate::independent_grader::GraderEvidence>,
) -> Vec<crate::independent_grader::GraderEvidence> {
    if observations.len() > MAX_PRIOR_READBACKS {
        let drop_count = observations.len() - MAX_PRIOR_READBACKS;
        observations.drain(EARLY_PRIOR_READBACKS..EARLY_PRIOR_READBACKS + drop_count);
    }
    let lengths: Vec<usize> = observations
        .iter()
        .map(|o| o.value.as_str().map_or(0, |t| t.chars().count()))
        .collect();
    let caps = share_char_budget(&lengths, MAX_PRIOR_READ_TOTAL_CHARS, MAX_PRIOR_READ_CHARS);
    for (index, observation) in observations.iter_mut().enumerate() {
        observation.id = format!("pre-read-{}", index + 1);
        if let Some(text) = observation.value.as_str() {
            observation.value = serde_json::Value::String(summarize_output(text, caps[index]));
        }
    }
    observations
}

#[cfg(test)]
fn eligible_prior_readbacks(
    reads: &[(std::time::Instant, crate::independent_grader::GraderEvidence)],
) -> Vec<crate::independent_grader::GraderEvidence> {
    bound_prior_readbacks(fresh_prior_readbacks(reads))
}

/// Per-item character caps that fit `total`: items shorter than an even
/// share keep their full length (up to `max_each`), and what they leave
/// unused is split among the longer ones. Every item keeps some text, so
/// no observation is dropped to make room for another.
fn share_char_budget(lengths: &[usize], total: usize, max_each: usize) -> Vec<usize> {
    let mut caps = vec![0; lengths.len()];
    let mut order: Vec<usize> = (0..lengths.len()).collect();
    order.sort_by_key(|&i| lengths[i]);
    let mut remaining = total;
    for (done, &i) in order.iter().enumerate() {
        let share = remaining / (order.len() - done);
        caps[i] = lengths[i].min(max_each).min(share);
        remaining -= caps[i];
    }
    caps
}

const PRIORITY_OUTPUT_KEYS: &[&str] = &[
    "ok",
    "status",
    "success",
    "state",
    "code",
    "error",
    "message",
    "id",
    "event_id",
    "receipt",
    "confirmation",
    "result",
    "updated",
    "created",
    "deleted",
    "count",
    "total",
];

fn clip_head_tail(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    // Size the kept text by the marker's real length, so a clipped result
    // is exactly `max_chars` long and callers' minimum lengths hold. The
    // marker's digit count depends on how much is omitted, which depends
    // on the kept length: take the first consistent digit count (one
    // exists, since the omitted count only grows with the digit count).
    let marker = |omitted: usize| format!("\n...[truncated {omitted} chars]...\n");
    let fixed = marker(0).chars().count() - 1;
    let body = (1..=20).find_map(|digits| {
        let body = max_chars.checked_sub(fixed + digits)?;
        let omitted = total - body;
        (omitted.to_string().len() == digits).then_some(body)
    });
    let Some(body) = body.filter(|&b| b > 0) else {
        return text.chars().take(max_chars).collect();
    };
    let head_len = (body * 3) / 5;
    let tail_len = body - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(total - tail_len).collect();
    format!("{head}{}{tail}", marker(total - body))
}

fn compact_json_value(v: &serde_json::Value, string_cap: usize) -> serde_json::Value {
    match v {
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_) => v.clone(),
        serde_json::Value::String(s) => {
            if s.chars().count() <= string_cap {
                serde_json::Value::String(s.clone())
            } else {
                serde_json::Value::String(clip_head_tail(s, string_cap))
            }
        }
        serde_json::Value::Array(arr) => {
            let compact = serde_json::to_string(v).unwrap_or_default();
            if compact.chars().count() <= string_cap {
                v.clone()
            } else {
                serde_json::json!({"_truncated_array_len": arr.len()})
            }
        }
        serde_json::Value::Object(obj) => {
            let compact = serde_json::to_string(v).unwrap_or_default();
            if compact.chars().count() <= string_cap {
                v.clone()
            } else {
                serde_json::json!({"_truncated_object_keys": obj.len()})
            }
        }
    }
}

/// Redact secrets and bound runtime tool output while preserving key
/// status/receipt fields in JSON responses and head+tail context in text.
fn summarize_output(raw: &str, max_chars: usize) -> String {
    let redacted = hatch_core::secrets::redact(raw);
    if redacted.chars().count() <= max_chars {
        return redacted;
    }
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&redacted) {
        let compact = serde_json::to_string(&map).unwrap_or_default();
        if compact.chars().count() <= max_chars {
            return compact;
        }
        let mut kept = serde_json::Map::new();
        let mut omitted_keys = 0usize;
        // Pass 1: priority status / id / receipt / error fields first.
        for &key in PRIORITY_OUTPUT_KEYS {
            if let Some(val) = map.get(key) {
                let candidate_val = compact_json_value(val, 240);
                kept.insert(key.to_string(), candidate_val);
                if serde_json::to_string(&kept).unwrap_or_default().chars().count() > max_chars {
                    kept.remove(key);
                    omitted_keys += 1;
                }
            }
        }
        // Pass 2: remaining fields, preferring scalars and compact values.
        for (key, val) in &map {
            if kept.contains_key(key) {
                continue;
            }
            let candidate_val = compact_json_value(val, 160);
            kept.insert(key.clone(), candidate_val);
            if serde_json::to_string(&kept).unwrap_or_default().chars().count() > max_chars {
                kept.remove(key);
                omitted_keys += 1;
            }
        }
        if omitted_keys > 0 {
            kept.insert("_truncated_keys".into(), serde_json::json!(omitted_keys));
            if serde_json::to_string(&kept).unwrap_or_default().chars().count() > max_chars {
                kept.remove("_truncated_keys");
            }
        }
        if !kept.is_empty() {
            let serialized = serde_json::to_string(&kept).unwrap_or_default();
            if serialized.chars().count() <= max_chars {
                return serialized;
            }
        }
    }
    clip_head_tail(&redacted, max_chars)
}

pub(crate) fn check(
    agent: &Agent<'_>,
    input: &CheckInput,
    report: &mut TurnReport,
) -> Result<Decision> {
    let CheckInput {
        session,
        turn_id,
        task_effects,
        remediating,
        remediation_keys,
        prior_readbacks,
        readbacks,
        now,
        cancel,
        ..
    } = *input;
    let direct_effects: Vec<&DirectEffect> = task_effects
        .iter()
        .filter_map(|e| match e {
            TaskEffect::Direct(d) => Some(d),
            TaskEffect::Approval(_) => None,
        })
        .collect();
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
    let mut pending_approvals: Vec<&Approval> = Vec::new();
    let mut unverified_approvals: HashMap<String, ReconsideredEffect> = HashMap::new();
    let mut unverified_approval_order: Vec<String> = Vec::new();
    let mut semantic_evidence = Vec::new();
    let mut resumed_observations = Vec::new();
    for a in &approvals {
        cancel.check()?;
        let id = &a.id;
        if superseded.contains(id.as_str()) {
            continue;
        }
        if matches!(a.status, ApprovalStatus::Pending | ApprovalStatus::Approved) {
            pending_approvals.push(a);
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
        if latest.as_ref().is_some_and(semantically_concluded) {
            // Independent semantic grading already settled this approval
            // (verified success or verified failure); historical
            // conclusions do not expire with freshness.
            continue;
        }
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
            if r.verdict == Verdict::NotApplicable
                && a.class == hatch_policy::ActionClass::BrowserSubmit
                && a.payload_intact()
                && mode == VerificationMode::Enforce
                && (report.approvals.contains(id) || input.task_approvals.contains(id))
            {
                // External browser submissions have no deterministic L1
                // independent readback executor; route them through the same
                // post-action readback + semantic verification gate as direct
                // state-changing effects until a Pass report is persisted.
                // Never pass raw `a.payload` (may contain form values, URLs,
                // or screenshot paths) into the grader rubric.
                unverified_approval_order.push(id.clone());
                unverified_approvals.insert(
                    id.clone(),
                    ReconsideredEffect {
                        tool: a.kind.clone(),
                        arguments: minimal_approval_action(a),
                        status: "executed".into(),
                        output: record.output.clone(),
                        key: Some(id.clone()),
                    },
                );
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
                            after_effect_count: None,
                            value: serde_json::to_value(fields).unwrap_or_default(),
                        });
                    }
                } else {
                    semantic_evidence.push(match observed {
                        Some(fields) => crate::independent_grader::GraderEvidence {
                            id: id.clone(),
                            source: format!("{}:observed", a.kind),
                            after_effect_count: None,
                            value: serde_json::to_value(&fields).unwrap_or(serde_json::Value::Null),
                        },
                        None => crate::independent_grader::GraderEvidence {
                            id: id.clone(),
                            source: "approved payload (L1-verified; no observed projection)".into(),
                            after_effect_count: None,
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
    // Preserve execution order. Only observations after the last write
    // (`after_effect_count == total_executed`) are eligible final readbacks.
    // A pending approval still prevents completion.
    let pending = pending_approvals.len();
    let has_unverified_approval = !unverified_approvals.is_empty();
    let enforce = VerificationMode::configured()? == VerificationMode::Enforce;
    let mut historical_direct: Vec<ReconsideredEffect> = Vec::new();
    for (key, _, record) in store.records(&owner)? {
        if key.starts_with("direct:") && record.mode == VerificationMode::Enforce {
            let in_task = direct_effects.iter().any(|d| d.key.as_deref() == Some(key.as_str()));
            let covered = in_task || remediation_keys.iter().any(|k| k == &key);
            // An action settled in an earlier turn (accepted, or verified
            // as failed together with an accurate failure report) must not
            // block later, unrelated tasks in the same conversation.
            if record.phase == "verified"
                && store
                    .latest(&owner, 0, &key)?
                    .is_some_and(|r| r.concluded_pass() || semantically_concluded(&r))
            {
                continue;
            }
            if matches!(record.phase.as_str(), "executed" | "verified") && covered {
                if in_task {
                    continue;
                }
                if pending > 0 {
                    continue;
                }
                let contract: serde_json::Value =
                    serde_json::from_str(&record.contract).unwrap_or(serde_json::Value::Null);
                historical_direct.push(ReconsideredEffect {
                    tool: contract
                        .get("tool")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string(),
                    arguments: contract
                        .get("arguments")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                    status: record.phase.clone(),
                    output: record.output.clone(),
                    key: Some(key.clone()),
                });
                continue;
            }
            blockers.push(Blocker::with_key(
                BlockerKind::DirectEffect,
                format!("直接动作 {key} 缺少独立验收记录（{}）；需要人工核对", record.phase),
                Some(key.clone()),
            ));
        }
    }
    // Assemble all task effects in their true execution order:
    // historical direct effects first, then task_effects (interleaving direct
    // writes and executed approvals in execution order), then any remaining
    // unverified approvals not yet present in task_effects.
    let historical_direct_count = historical_direct.len();
    let mut ordered_effects: Vec<ReconsideredEffect> = historical_direct;
    let mut placed_approvals: HashSet<String> = HashSet::new();
    for effect in task_effects {
        match effect {
            TaskEffect::Direct(d) => ordered_effects.push(ReconsideredEffect {
                tool: d.tool.clone(),
                arguments: d.arguments.clone(),
                status: "executed".into(),
                output: d.output.clone(),
                key: d.key.clone(),
            }),
            TaskEffect::Approval(id) => {
                if let Some(u) = unverified_approvals.remove(id) {
                    placed_approvals.insert(id.clone());
                    ordered_effects.push(u);
                }
            }
        }
    }
    for id in &unverified_approval_order {
        if !placed_approvals.contains(id) {
            if let Some(u) = unverified_approvals.remove(id) {
                ordered_effects.push(u);
            }
        }
    }
    let total_executed = ordered_effects.len();

    // Partition readbacks strictly by `after_effect_count == total_executed` so
    // an observation captured before the latest write can never count as final
    // post-write evidence, even across remediation + approval boundaries.
    let raw_readbacks = eligible_readbacks(readbacks, input.reads_before_reminder);
    let mut final_readbacks = Vec::new();
    let mut demoted_readbacks = Vec::new();
    for mut obs in raw_readbacks {
        if let Some(count) = &mut obs.after_effect_count {
            *count += historical_direct_count;
            if *count < total_executed {
                if !obs
                    .source
                    .starts_with(crate::independent_grader::PRE_WRITE_READ_PREFIX)
                {
                    obs.source = format!(
                        "{}{}",
                        crate::independent_grader::PRE_WRITE_READ_PREFIX,
                        obs.source
                    );
                }
                demoted_readbacks.push(obs);
                continue;
            }
        }
        final_readbacks.push(obs);
    }
    for (index, obs) in final_readbacks.iter_mut().enumerate() {
        obs.id = format!("read-{}", index + 1);
    }

    let recheck = (remediating || !direct_effects.is_empty() || has_unverified_approval || historical_direct_count > 0)
        && !final_readbacks.is_empty()
        && pending == 0
        && agent.router.remaining_calls().is_none_or(|n| n > agent.config.reserved_model_calls)
        && enforce;

    if !recheck && pending == 0 && enforce {
        for effect in &ordered_effects {
            let is_direct = effect
                .key
                .as_deref()
                .is_none_or(|k| k.starts_with("direct:"));
            if is_direct {
                blockers.push(Blocker::with_key(
                    BlockerKind::DirectEffect,
                    format!("{} 缺少独立验收证据", effect.tool),
                    effect.key.clone(),
                ));
            } else {
                blockers.push(Blocker::with_key(
                    BlockerKind::Readback,
                    format!(
                        "{} 审批 {} 缺少执行后独立回读验收证据",
                        effect.tool,
                        effect.key.as_deref().unwrap_or("")
                    ),
                    effect.key.clone(),
                ));
            }
        }
    }
    let mut verified_failure: Option<String> = None;
    if recheck && blockers.is_empty() {
        let mut items: Vec<_> = ordered_effects.iter().enumerate().map(|(index, effect)| {
            let action = serde_json::json!({"tool": effect.tool, "arguments": effect.arguments});
            AcceptanceItem::Nl {
                id: format!("effect-{}", index + 1),
                expected: format!(
                    "Assess this action (execution record exec-{}) in execution order against the final state and the user's goal. Action arguments (untrusted, not proof of outcome): {}",
                    index + 1,
                    hatch_core::secrets::redact(&action.to_string())
                ),
            }
        }).collect();
        // The answer is a separate obligation, never a persisted action.
        // It can assert outcomes beyond the actions that produced records.
        items.push(AcceptanceItem::Nl {
            id: FINAL_ANSWER_ITEM.into(),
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
        let mut prior = fresh_prior_readbacks(prior_readbacks);
        for obs in &mut prior {
            if let Some(count) = &mut obs.after_effect_count {
                *count += historical_direct_count;
            }
        }
        // Demoted readbacks are later pre-write observations of the same
        // task: bound them together with the baseline reads.
        prior.extend(demoted_readbacks);
        let prior = bound_prior_readbacks(prior);
        let mut required_evidence = Vec::new();
        for (index, effect) in ordered_effects.iter().enumerate() {
            required_evidence.push(crate::independent_grader::GraderEvidence {
                id: format!("exec-{}", index + 1),
                source: crate::independent_grader::EXECUTION_RECORD_SOURCE.into(),
                after_effect_count: None,
                value: serde_json::json!({
                    "sequence": index + 1,
                    "total_executed_effects": total_executed,
                    "tool": effect.tool,
                    "status": effect.status,
                    "output": summarize_output(&effect.output, MAX_EXEC_OUTPUT_CHARS),
                }),
            });
        }
        required_evidence.extend(final_readbacks);
        required_evidence.extend(resumed_observations);
        let mut evidence = fit_prior_readbacks(
            prior,
            input.goal,
            &items,
            &required_evidence,
            input.candidate,
        );
        evidence.extend(required_evidence);
        let graded = semantic_grade(agent, input, evidence, report, items, true, true)?;
        let grade_step = report
            .verification
            .last()
            .map(|r| r.step_id.clone())
            .unwrap_or_default();
        match graded.blocked {
            Some(reason) => {
                // Grading ran with no other blocker and nothing pending, so
                // a verified failure is this decision's only blocker.
                if let Some(failure) = graded.verified_failure {
                    // The task failed, but each action keeps its own
                    // verdict: `effect-N` grades `ordered_effects[N-1]`
                    // (`exec-N`). A verified failure has only Pass/Fail
                    // effect verdicts; any other leaves that action open.
                    let mut passed: Vec<&String> = Vec::new();
                    let mut failed: Vec<&String> = Vec::new();
                    for (index, effect) in ordered_effects.iter().enumerate() {
                        let Some(key) = effect.key.as_ref() else { continue };
                        match graded.item_verdicts.get(&format!("effect-{}", index + 1)) {
                            Some(Verdict::Pass) => passed.push(key),
                            Some(Verdict::Fail) => failed.push(key),
                            _ => {}
                        }
                    }
                    conclude_effects(
                        &store,
                        &owner,
                        &passed,
                        Verdict::Pass,
                        SEMANTIC_PASS_RULE,
                        &format!("动作语义验收通过；所属任务已核实失败（{grade_step}）"),
                    )?;
                    conclude_effects(
                        &store,
                        &owner,
                        &failed,
                        Verdict::Fail,
                        VERIFIED_FAILURE_RULE,
                        &format!("已核实动作失败，失败报告经独立验收（{grade_step}）"),
                    )?;
                    verified_failure = Some(failure);
                }
                blockers.push(Blocker::new(BlockerKind::Semantic, reason));
            }
            None => {
                // Persist acceptance per action identity so later
                // turns recognise these effects as verified instead
                // of re-blocking on their executed records.
                let keys: Vec<&String> =
                    ordered_effects.iter().filter_map(|e| e.key.as_ref()).collect();
                conclude_effects(
                    &store,
                    &owner,
                    &keys,
                    Verdict::Pass,
                    SEMANTIC_PASS_RULE,
                    &format!("补救语义验收通过（{grade_step}）"),
                )?;
            }
        }
    }
    if !blockers.is_empty() {
        // Keep the task blocked, but deliver the verified candidate. Set only
        // by the grade above, whose blocker is then the only one.
        if let Some(failure) = verified_failure {
            return Ok(Decision {
                text: None,
                blocked: true,
                blockers,
                pending,
                verified_failure: Some(failure),
            });
        }
        let details: Vec<&str> = blockers.iter().map(|b| b.detail.as_str()).collect();
        return Ok(Decision {
            text: Some(format!(
                "任务尚未通过验证：{}。已经生效的动作不会自动重做。",
                details.join("；")
            )),
            blocked: true,
            blockers,
            pending,
            verified_failure: None,
        });
    }
    if !pending_approvals.is_empty() {
        return Ok(Decision {
            text: Some(format_pending_approvals(&pending_approvals)),
            blocked: false,
            blockers,
            pending,
            verified_failure: None,
        });
    }
    if !semantic_evidence.is_empty()
        && std::env::var("HATCH_SEMANTIC_VERIFICATION").ok().as_deref() == Some("1")
    {
        let items = rubric_items(agent, input.goal)?;
        let text = semantic_grade(
            agent, input, semantic_evidence, report, items, AcceptanceEnforce::configured()?.l3, false,
        )?
        .blocked;
        let blockers = match &text {
            Some(t) => vec![Blocker::new(BlockerKind::Semantic, t.clone())],
            None => Vec::new(),
        };
        return Ok(Decision {
            blocked: text.is_some(),
            text,
            blockers,
            pending,
            verified_failure: None,
        });
    }
    Ok(Decision {
        text: None,
        blocked: false,
        blockers,
        pending,
        verified_failure: None,
    })
}

/// Persist one terminal semantic conclusion for each executed effect key.
fn conclude_effects(
    store: &VerificationStore<'_>,
    owner: &str,
    keys: &[&String],
    verdict: Verdict,
    rule: &str,
    reason: &str,
) -> Result<()> {
    for key in keys {
        if let Some(record) = store.get(owner, 0, key)? {
            if matches!(record.phase.as_str(), "executed" | "verified") {
                let check = EvidenceCheck {
                    verdict: verdict.clone(),
                    ..EvidenceCheck::unknown(rule, reason)
                };
                store.save(&VerificationReport {
                    owner: owner.to_string(),
                    version: 0,
                    step_id: (*key).clone(),
                    contract_digest: digest(record.contract.as_bytes()),
                    rules_digest: digest(RULESET.as_bytes()),
                    mode: record.mode,
                    attempt: record.attempts + 1,
                    observed_at: to_rfc3339(&hatch_core::time::now()),
                    verdict: verdict.clone(),
                    shadow_verdict: Some(verdict.clone()),
                    checks: vec![check],
                })?;
            }
        }
    }
    Ok(())
}

/// A rejected ordered-effect grade that is nonetheless a trustworthy
/// failure report: every rubric item has a definite verdict (no ambiguity);
/// at least one effect item failed; every failed `effect-N` cites its own
/// execution record `exec-N` (the action ran) AND at least one post-action
/// observation (the final state shows the failure); and the candidate item
/// passed while citing at least one post-action observation. Anything weaker
/// (an ambiguous item, a failure resting on the execution record alone, an
/// answer backed only by execution records or pre-write reads) stays an
/// ordinary block.
fn is_verified_failure(
    items: &[AcceptanceItem],
    checks: &[EvidenceCheck],
    cited: &HashMap<String, Vec<String>>,
    post_action_ids: &HashSet<String>,
) -> bool {
    let mut effect_failed = false;
    let mut answer_backed = false;
    for item in items {
        let id = item.id();
        let rule = format!("cross-step-v1:{id}");
        let Some(check) = checks.iter().find(|c| c.rule == rule) else {
            return false;
        };
        let evidence = cited.get(id).map(Vec::as_slice).unwrap_or(&[]);
        if id == FINAL_ANSWER_ITEM {
            if check.verdict != Verdict::Pass {
                return false;
            }
            answer_backed = evidence.iter().any(|e| post_action_ids.contains(e));
        } else {
            match check.verdict {
                Verdict::Pass => {}
                Verdict::Fail => {
                    let Some(suffix) = id.strip_prefix("effect-") else {
                        return false;
                    };
                    let own_exec = format!("exec-{suffix}");
                    let ran = evidence.iter().any(|e| e == &own_exec);
                    let observed = evidence.iter().any(|e| post_action_ids.contains(e));
                    if !(ran && observed) {
                        return false;
                    }
                    effect_failed = true;
                }
                _ => return false,
            }
        }
    }
    effect_failed && answer_backed
}

fn minimal_approval_action(a: &Approval) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("approval_id".into(), serde_json::json!(a.id));
    obj.insert("kind".into(), serde_json::json!(a.kind));
    let title = clip_inline(&hatch_core::secrets::redact(&a.title), MAX_PENDING_TITLE_CHARS);
    if !title.is_empty() {
        obj.insert("title".into(), serde_json::json!(title));
    }
    if let Some(session) = a
        .payload
        .get("session")
        .and_then(|v| v.as_str())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        })
    {
        obj.insert("session".into(), serde_json::json!(session));
    }
    serde_json::Value::Object(obj)
}

const MAX_PENDING_APPROVAL_LINES: usize = 8;
const MAX_PENDING_TITLE_CHARS: usize = 120;

fn clip_inline(s: &str, max_chars: usize) -> String {
    let normalized: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let mut out: String = normalized.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Build a concrete, runtime-trusted status message for unexecuted approvals
/// without relying on the model's untrusted candidate text or leaking raw
/// preview bodies (emails, web DOM text, form values, paths) into trusted
/// session history.
fn format_pending_approvals(pending: &[&Approval]) -> String {
    let mut out = format!(
        "已有 {} 项动作等待审批或执行，任务尚未完成：\n",
        pending.len()
    );
    let mut has_pending = false;
    for a in pending.iter().take(MAX_PENDING_APPROVAL_LINES) {
        let status = match a.status {
            ApprovalStatus::Pending => {
                has_pending = true;
                "待审批，尚未执行"
            }
            ApprovalStatus::Approved => "已批准，等待执行",
            _ => a.status.as_str(),
        };
        let title_redacted = hatch_core::secrets::redact(&a.title);
        let title = clip_inline(&title_redacted, MAX_PENDING_TITLE_CHARS);
        let title_part = if title.is_empty() {
            String::new()
        } else {
            let quoted = serde_json::to_string(&title).unwrap_or_else(|_| format!("\"{title}\""));
            format!("；动作标题：{quoted}")
        };
        out.push_str(&format!(
            "- 动作类型：{}{title_part}；审批编号：{}；状态：{status}\n",
            a.kind, a.id
        ));
    }
    if pending.len() > MAX_PENDING_APPROVAL_LINES {
        out.push_str(&format!(
            "- 另有 {} 项待审批或待执行动作，可在审批列表中查看。\n",
            pending.len() - MAX_PENDING_APPROVAL_LINES
        ));
    }
    if has_pending {
        out.push_str("完整详情可在审批列表中查看；请批准或拒绝后再继续，批准前不会自动执行。");
    } else {
        out.push_str("已批准的动作尚未执行完成，完整详情与执行状态可在审批列表中查看。");
    }
    out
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
) -> Result<SemanticGrade> {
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
        return Ok(SemanticGrade {
            blocked: None,
            verified_failure: None,
            item_verdicts: HashMap::new(),
        });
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
        serde_json::to_string(&evidence)
            .unwrap_or_default()
            .as_bytes(),
    );
    let key = format!("semantic:{}", hatch_core::ids::random_id("grade"));
    let owner = format!("chat:{session}");
    let mut contract = serde_json::json!({"goal":goal,"rubric":rubric,"evidence_digest":evidence_digest});
    if sequence {
        contract["protocol"] = "ordered-effects-v3".into();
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
    let post_action_ids: HashSet<String> = evidence
        .iter()
        .filter(|e| crate::independent_grader::is_post_write_observation(e))
        .map(|e| e.id.clone())
        .collect();
    // Evidence each item cited; empty when the grader call itself failed.
    let mut cited: HashMap<String, Vec<String>> = HashMap::new();
    let grade = if sequence { grade_sequence } else { grade };
    let checks = match grade(agent.router, goal, &rubric, &evidence, candidate, cancel) {
        Ok((graded, usage)) => {
            crate::report::add_usage(&mut report.usage, &usage);
            for g in &graded.items {
                cited.insert(g.id.clone(), g.evidence.clone());
            }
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
    let (blocked, verified_failure) = if r.accepted() {
        (None, None)
    } else {
        let verified = sequence
            && enforced
            && r.mode == VerificationMode::Enforce
            && is_verified_failure(&items, &r.checks, &cited, &post_action_ids);
        (
            Some(format!(
                "任务未通过独立语义验收：{}。请核对，不会自动重复已执行动作。",
                r.reason()
            )),
            verified.then(|| r.reason()),
        )
    };
    let item_verdicts = r
        .checks
        .iter()
        .filter_map(|c| {
            c.rule
                .strip_prefix("cross-step-v1:")
                .map(|id| (id.to_string(), c.verdict.clone()))
        })
        .collect();
    report.verification.push(r);
    Ok(SemanticGrade {
        blocked,
        verified_failure,
        item_verdicts,
    })
}


#[cfg(test)]
mod tests {
    use super::{
        bound_prior_readbacks, clip_head_tail, eligible_prior_readbacks, eligible_readbacks,
        fit_prior_readbacks,
        format_pending_approvals, share_char_budget, summarize_output, AcceptanceItem,
        EARLY_PRIOR_READBACKS, MAX_PRIOR_READBACKS, MAX_PRIOR_READ_CHARS,
        MAX_PRIOR_READ_TOTAL_CHARS, MIN_CLIPPED_PRIOR_READ_CHARS,
    };
    use crate::independent_grader::{GraderEvidence, PRE_WRITE_READ_PREFIX};
    use hatch_policy::{ActionClass, Approval, ApprovalStatus};
    use std::time::{Duration, Instant};

    fn sample_approval(
        id: &str,
        kind: &str,
        title: &str,
        preview: &str,
        status: ApprovalStatus,
    ) -> Approval {
        let now = hatch_core::time::now();
        Approval {
            id: id.into(),
            idempotency_key: format!("key-{id}"),
            kind: kind.into(),
            class: ActionClass::BrowserSubmit,
            title: title.into(),
            preview: preview.into(),
            payload: serde_json::json!({}),
            payload_hash: String::new(),
            reasons: Vec::new(),
            status,
            origin: "chat:s".into(),
            turn_id: "turn_1".into(),
            created_at: now,
            expires_at: now,
            decided_at: None,
            note: String::new(),
        }
    }

    #[test]
    fn pending_approval_report_includes_concrete_action_id_status_and_excludes_preview() {
        let a1 = sample_approval(
            "apr_submit_1",
            "browser_click",
            "浏览器提交：「正式提交报名」 token=sk-secret1234567890abcdef1234567890",
            "PRIVATE_PREVIEW_BODY_AND_FORM_VALUE",
            ApprovalStatus::Pending,
        );
        let msg = format_pending_approvals(&[&a1]);
        assert!(msg.contains("已有 1 项动作等待审批或执行"), "{msg}");
        assert!(msg.contains("浏览器提交：「正式提交报名」"), "{msg}");
        assert!(msg.contains("browser_click"), "{msg}");
        assert!(msg.contains("apr_submit_1"), "{msg}");
        assert!(msg.contains("待审批，尚未执行"), "{msg}");
        assert!(msg.contains("批准前不会自动执行"), "{msg}");
        assert!(!msg.contains("sk-secret1234567890abcdef1234567890"), "{msg}");
        assert!(!msg.contains("PRIVATE_PREVIEW_BODY_AND_FORM_VALUE"), "{msg}");

        let a2 = sample_approval(
            "apr_exec_2",
            "write_file",
            "",
            "PRIVATE_FILE_CONTENT",
            ApprovalStatus::Approved,
        );
        let approved_msg = format_pending_approvals(&[&a2]);
        assert!(approved_msg.contains("write_file"), "{approved_msg}");
        assert!(approved_msg.contains("apr_exec_2"), "{approved_msg}");
        assert!(approved_msg.contains("已批准，等待执行"), "{approved_msg}");
        assert!(
            approved_msg.contains("已批准的动作尚未执行完成"),
            "{approved_msg}"
        );
        assert!(!approved_msg.contains("动作标题："), "{approved_msg}");
        assert!(!approved_msg.contains("PRIVATE_FILE_CONTENT"), "{approved_msg}");
    }

    #[test]
    fn expired_or_already_graded_observations_cannot_trigger_a_grade() {
        let now = Instant::now();
        let old = now - Duration::from_secs(hatch_plan::verification::MAX_EVIDENCE_AGE_SECS as u64 + 1);
        let read = |id: &str| GraderEvidence {
            id: id.into(),
            source: "snapshot".into(),
            after_effect_count: Some(1),
            value: serde_json::json!("ok"),
        };
        let reads = [(old, read("read-1")), (now, read("read-2"))];
        assert!(eligible_readbacks(&reads[..1], 0).is_empty());
        assert!(eligible_readbacks(&reads, 2).is_empty());
        let fresh = eligible_readbacks(&reads, 1);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].id, "read-2");
    }

    #[test]
    fn prior_readbacks_drop_expired_and_bound_the_middle() {
        let now = Instant::now();
        let old = now - Duration::from_secs(hatch_plan::verification::MAX_EVIDENCE_AGE_SECS as u64 + 1);
        let mut reads = vec![(
            old,
            GraderEvidence {
                id: "pre-read-0".into(),
                source: format!("{PRE_WRITE_READ_PREFIX}read_calendar"),
                after_effect_count: Some(0),
                value: serde_json::json!("stale"),
            },
        )];
        for i in 1..=8 {
            reads.push((
                now,
                GraderEvidence {
                    id: format!("pre-read-{i}"),
                    source: format!("{PRE_WRITE_READ_PREFIX}read_calendar"),
                    after_effect_count: Some(0),
                    value: serde_json::json!(format!("baseline-{i}")),
                },
            ));
        }
        let kept = eligible_prior_readbacks(&reads);
        assert_eq!(kept.len(), 8, "expired dropped, all fresh kept");
        assert_eq!(kept[0].id, "pre-read-1");
        assert_eq!(kept[0].value, "baseline-1");
        assert_eq!(kept[7].id, "pre-read-8");
        assert_eq!(kept[7].value, "baseline-8");

        for i in 9..=MAX_PRIOR_READBACKS + 2 {
            reads.push((
                now,
                GraderEvidence {
                    id: format!("pre-read-{i}"),
                    source: format!("{PRE_WRITE_READ_PREFIX}read_calendar"),
                    after_effect_count: Some(0),
                    value: serde_json::json!(format!("baseline-{i}")),
                },
            ));
        }
        let kept = eligible_prior_readbacks(&reads);
        assert_eq!(kept.len(), MAX_PRIOR_READBACKS);
        // Past the bound the middle of the run goes: the earliest reads
        // (where constraint sources usually are) and the latest both stay.
        let values: Vec<_> = kept.iter().map(|o| o.value.as_str().unwrap().to_string()).collect();
        assert_eq!(values[0], "baseline-1");
        assert_eq!(values[EARLY_PRIOR_READBACKS - 1], format!("baseline-{EARLY_PRIOR_READBACKS}"));
        assert_eq!(values[EARLY_PRIOR_READBACKS], format!("baseline-{}", EARLY_PRIOR_READBACKS + 3));
        assert_eq!(values[MAX_PRIOR_READBACKS - 1], format!("baseline-{}", MAX_PRIOR_READBACKS + 2));
        assert_eq!(kept[MAX_PRIOR_READBACKS - 1].id, format!("pre-read-{MAX_PRIOR_READBACKS}"));
    }

    const RULE: &str = "Policy page. Orders to zone North ship only on route K3; other routes do not serve North.";

    fn pre_read(source: &str, text: String) -> GraderEvidence {
        GraderEvidence {
            id: "pre-read-0".into(),
            source: format!("{PRE_WRITE_READ_PREFIX}{source}"),
            after_effect_count: Some(0),
            value: serde_json::json!(text),
        }
    }

    fn long_page(label: &str) -> String {
        format!("Title: {label}\nBody:\n{}", "Item details and controls. ".repeat(200))
    }

    /// An early constraint source (a policy page) must survive later page
    /// views and form echoes, past the count bound too, and readbacks
    /// demoted by a later write share the same bound and budget.
    #[test]
    fn early_constraint_read_survives_later_reads_and_shares_the_budget() {
        let mut observations = vec![pre_read("browser_open", long_page("home")), pre_read("browser_open", RULE.into())];
        for i in 0..MAX_PRIOR_READBACKS + 6 {
            observations.push(pre_read("browser_open", long_page(&format!("item-{i}"))));
        }
        observations.push(pre_read("browser_select", "Selected \"2\" (not submitted yet)".into()));
        // Demoted readbacks arrive raw (never summarized) and last.
        observations.push(pre_read("browser_read", "Receipt view. ".repeat(4000)));

        let kept = bound_prior_readbacks(observations);
        assert_eq!(kept.len(), MAX_PRIOR_READBACKS);
        let texts: Vec<&str> = kept.iter().map(|o| o.value.as_str().unwrap()).collect();
        assert_eq!(texts[1], RULE, "policy read kept whole");
        assert!(texts[MAX_PRIOR_READBACKS - 1].starts_with("Receipt view."), "latest demoted read kept");
        let total: usize = texts.iter().map(|t| t.chars().count()).sum();
        assert!(total <= MAX_PRIOR_READ_TOTAL_CHARS, "{total}");
        assert!(texts.iter().all(|t| t.chars().count() <= MAX_PRIOR_READ_CHARS));
        for (index, obs) in kept.iter().enumerate() {
            assert_eq!(obs.id, format!("pre-read-{}", index + 1));
        }
    }

    /// Under the 128KB payload limit, reads shrink together rather than
    /// the oldest being dropped; required evidence is never cut.
    #[test]
    fn payload_pressure_shrinks_reads_instead_of_dropping_early_ones() {
        let items = vec![AcceptanceItem::Nl { id: "final-answer".into(), expected: "check the answer".into() }];
        let required = vec![GraderEvidence {
            id: "exec-1".into(),
            source: crate::independent_grader::EXECUTION_RECORD_SOURCE.into(),
            after_effect_count: None,
            value: serde_json::json!("x".repeat(crate::independent_grader::MAX_PAYLOAD_BYTES - 14_000)),
        }];
        let mut prior = vec![pre_read("browser_open", RULE.into())];
        for i in 0..10 {
            prior.push(pre_read("browser_open", format!("{}{}", long_page(&format!("item-{i}")), "y".repeat(2048))));
        }
        let fitted = fit_prior_readbacks(prior.clone(), "goal", &items, &required, "answer");
        let mut combined = fitted.clone();
        combined.extend(required.iter().cloned());
        let rubric = vec![crate::independent_grader::RubricItem { id: "final-answer".into(), expected: "check the answer".into() }];
        let bytes = crate::independent_grader::payload_text("goal", &rubric, &combined, "answer").len();
        assert!(bytes <= crate::independent_grader::MAX_PAYLOAD_BYTES, "{bytes}");
        assert_eq!(fitted.len(), prior.len(), "every read kept, clipped");
        assert_eq!(fitted[0].value, RULE, "short early read kept whole");
        assert!(fitted[1..].iter().all(|o| {
            let n = o.value.as_str().unwrap().chars().count();
            (MIN_CLIPPED_PRIOR_READ_CHARS..5000).contains(&n)
        }));

        // With almost no room, reads are dropped from the middle: the early
        // policy read and the latest read stay, each at least the floor.
        let tight = vec![GraderEvidence {
            value: serde_json::json!("x".repeat(crate::independent_grader::MAX_PAYLOAD_BYTES - 1_500)),
            ..required[0].clone()
        }];
        let fitted = fit_prior_readbacks(prior, "goal", &items, &tight, "answer");
        assert!((2..11).contains(&fitted.len()), "{}", fitted.len());
        assert_eq!(fitted[0].value, RULE);
        assert!(fitted.last().unwrap().value.as_str().unwrap().contains("item-9"));
        assert!(fitted[1..]
            .iter()
            .all(|o| o.value.as_str().unwrap().chars().count() >= MIN_CLIPPED_PRIOR_READ_CHARS));
        for (index, obs) in fitted.iter().enumerate() {
            assert_eq!(obs.id, format!("pre-read-{}", index + 1));
        }
    }

    /// A clipped text is exactly the requested length: the kept body is
    /// sized by the marker's real length (its digit count varies), so a
    /// caller's minimum such as the 256-character floor always holds.
    #[test]
    fn clip_head_tail_hits_the_requested_length_exactly() {
        for total in [257, 300, 999, 1000, 1001, 1026, 1027, 10_025, 10_027, 100_041] {
            let text: String = "ab".repeat(total).chars().take(total).collect();
            for max in [28, 40, 120, MIN_CLIPPED_PRIOR_READ_CHARS, 1000, 2048] {
                let clipped = clip_head_tail(&text, max);
                let expected = total.min(max);
                assert_eq!(clipped.chars().count(), expected, "total={total} max={max}");
            }
        }
        let utf8 = format!("开始{}结束", "测".repeat(3000));
        let clipped = clip_head_tail(&utf8, MIN_CLIPPED_PRIOR_READ_CHARS);
        assert_eq!(clipped.chars().count(), MIN_CLIPPED_PRIOR_READ_CHARS);
        assert!(clipped.starts_with("开始") && clipped.ends_with("结束"));
    }

    /// Many long reads with little payload room (24 reads, about 8KB left):
    /// every read the grader still sees keeps at least the floor.
    #[test]
    fn payload_pressure_never_clips_a_read_below_the_floor() {
        let items = vec![AcceptanceItem::Nl { id: "final-answer".into(), expected: "check the answer".into() }];
        let prior: Vec<_> = (0..MAX_PRIOR_READBACKS)
            .map(|i| pre_read("browser_open", long_page(&format!("item-{i}"))))
            .collect();
        for room in [4_000, 8_200, 9_000, 12_000] {
            let required = vec![GraderEvidence {
                id: "exec-1".into(),
                source: crate::independent_grader::EXECUTION_RECORD_SOURCE.into(),
                after_effect_count: None,
                value: serde_json::json!("x".repeat(crate::independent_grader::MAX_PAYLOAD_BYTES - room)),
            }];
            let fitted = fit_prior_readbacks(prior.clone(), "goal", &items, &required, "answer");
            assert!(!fitted.is_empty(), "room={room}");
            let shortest = fitted
                .iter()
                .map(|o| o.value.as_str().unwrap().chars().count())
                .min()
                .unwrap();
            assert!(shortest >= MIN_CLIPPED_PRIOR_READ_CHARS, "room={room} shortest={shortest}");
            assert!(fitted[0].value.as_str().unwrap().contains("item-0"), "earliest read kept");
            assert!(fitted.last().unwrap().value.as_str().unwrap().contains(&format!("item-{}", MAX_PRIOR_READBACKS - 1)));
        }
    }

    #[test]
    fn char_budget_gives_short_items_full_text_and_splits_the_rest() {
        assert_eq!(share_char_budget(&[10, 5000, 5000], 1000, 2048), vec![10, 495, 495]);
        assert_eq!(share_char_budget(&[100, 200], 1000, 2048), vec![100, 200]);
        assert_eq!(share_char_budget(&[5000, 5000], 100_000, 2048), vec![2048, 2048]);
        assert_eq!(share_char_budget(&[], 1000, 2048), Vec::<usize>::new());
        for n in 1..=MAX_PRIOR_READBACKS {
            let caps = share_char_budget(&vec![9999; n], MAX_PRIOR_READ_TOTAL_CHARS, MAX_PRIOR_READ_CHARS);
            assert!(caps.iter().sum::<usize>() <= MAX_PRIOR_READ_TOTAL_CHARS);
            assert!(caps.iter().all(|&c| c >= MAX_PRIOR_READ_TOTAL_CHARS / MAX_PRIOR_READBACKS));
        }
    }

    #[test]
    fn summarize_output_preserves_json_status_and_id_fields() {
        let huge = "x".repeat(4000);
        let raw = serde_json::json!({
            "blob": huge,
            "nested": {"items": vec!["a"; 400]},
            "status": "ok",
            "event_id": "evt_42",
            "receipt": "rcpt_999"
        })
        .to_string();
        let summary = summarize_output(&raw, 300);
        assert!(summary.chars().count() <= 300, "{summary}");
        let parsed: serde_json::Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(parsed["status"], "ok");
        assert_eq!(parsed["event_id"], "evt_42");
        assert_eq!(parsed["receipt"], "rcpt_999");
    }

    #[test]
    fn summarize_output_preserves_utf8_head_and_tail() {
        let raw = format!("开始：{}，结束回执：成功编号42", "测".repeat(500));
        let summary = summarize_output(&raw, 120);
        assert!(summary.chars().count() <= 120, "{summary}");
        assert!(summary.starts_with("开始："));
        assert!(summary.ends_with("成功编号42"));
        assert!(summary.contains("[truncated"));
    }
}
