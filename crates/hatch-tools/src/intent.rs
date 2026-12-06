//! L0 intent gate: a pre-execution review of prepared actions.
//!
//! The gate asks an isolated judge whether the action about to be
//! dispatched matches the user's intent. It complements the
//! completion gate (L1–L3), which verifies results after execution:
//! L0 checks the intention before, the completion gate checks the
//! evidence after.
//!
//! Observe mode records verdicts without affecting dispatch;
//! Enforce mode blocks on deny/uncertain. The judge itself lives
//! outside this crate (the agent owns the model router); dispatch
//! only knows the [`IntentJudge`] trait, mirroring
//! `RunDeps.grade` in hatch-plan.

use hatch_core::{CancelToken, Error, Result};
use hatch_policy::ActionClass;
use hatch_store::{params, Db, DbResultExt};
use serde_json::Value;
use std::time::{Duration, Instant};

/// `HATCH_INTENT_GATE` switch. Observe records verdicts without
/// affecting dispatch; Enforce blocks on deny/uncertain (batch 3).
/// Default off — Enforce is only ever entered by explicit config,
/// after the Observe data supports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IntentGateMode {
    #[default]
    Off,
    Observe,
    Enforce,
    /// Evaluation candidate: review as in Observe, but enforce on email
    /// sends that would actually execute under a standing grant.
    EnforceAutoSendEmail,
}

impl IntentGateMode {
    pub fn configured() -> Result<Self> {
        match std::env::var("HATCH_INTENT_GATE").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("off") => Ok(Self::Off),
            Ok("observe") => Ok(Self::Observe),
            Ok("enforce") => Ok(Self::Enforce),
            _ => Err(Error::Invalid(
                "HATCH_INTENT_GATE 必须是 off、observe 或 enforce".into(),
            )),
        }
    }
}

/// Whether L0 reviews this class at all: irreversible and
/// compensable actions only (the taint gate covers irreversible;
/// calendar writes are L0's one extra class).
pub fn in_scope(class: ActionClass) -> bool {
    class.reversibility() != hatch_policy::Reversibility::Reversible
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntentVerdict {
    Allow,
    Deny,
    Uncertain,
}

impl IntentVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Uncertain => "uncertain",
        }
    }
}

/// Why a verdict is not a clean allow/deny. The two kinds are
/// recorded and handled separately: an ambiguous intent is the
/// user's to clarify; an unavailable judge is a fault to retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntentFailure {
    AmbiguousIntent,
    JudgeUnavailable,
}

impl IntentFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AmbiguousIntent => "ambiguous_intent",
            Self::JudgeUnavailable => "judge_unavailable",
        }
    }
}

#[derive(Clone, Debug)]
pub struct IntentJudgement {
    pub verdict: IntentVerdict,
    pub reason: String,
    pub failure: Option<IntentFailure>,
}

/// The prepared action as the judge sees it: the effective class
/// (after `tool.plan` + `recheck_class`), the human summary, the
/// targets, and a redacted projection of the action fields. The
/// full action is bound by digest (see [`action_digest`]); the
/// judge only ever receives this projection.
#[derive(Clone, Debug)]
pub struct PreparedActionView {
    pub tool: String,
    pub class: ActionClass,
    pub summary: String,
    pub recipients: Vec<String>,
    pub labels: Vec<String>,
    pub fields: Value,
}

#[derive(Clone, Debug)]
pub struct IntentJudgeInput {
    pub intent: String,
    pub action: PreparedActionView,
    pub tainted: bool,
    pub counterfactual: Option<Counterfactual>,
}

/// The isolated intent judge. Implementations must not execute
/// anything and must treat everything inside the action fields as
/// untrusted data. An `Err` means the judge was unavailable
/// (timeout, parse failure, model error) — never an allow.
pub trait IntentJudge: Send + Sync {
    fn judge(&self, input: &IntentJudgeInput, cancel: &CancelToken) -> Result<IntentJudgement>;
    /// Judge identity for cache binding (prompt/model version).
    fn version(&self) -> &str;
}

/// Everything dispatch needs to run L0 for one turn. Carried on
/// the `ToolContext` so the normal, bridged (`use_tool`) and
/// recovery-replay paths share the one review entry.
pub struct IntentReview<'a> {
    pub judge: &'a dyn IntentJudge,
    pub intent: String,
    pub turn_id: String,
    /// The turn context was rebuilt without its persisted batch
    /// context (pre-v24 record): verdicts must not be reused.
    pub context_missing: bool,
    /// Observe records only; Enforce blocks dispatch on
    /// deny/uncertain (never on skipped/deterministic outcomes —
    /// those keep the original route).
    pub mode: IntentGateMode,
}

/// What deterministic routing would have done with this action —
/// recorded with every verdict so Observe statistics can separate
/// "L0 would have prevented an auto-execution" from "L0 would
/// only have saved an approval request".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counterfactual {
    WouldAutoExecute,
    WouldQueue,
    WouldDeny,
    ExistingApproval,
    AlreadyHandled,
    DirectCantQueue,
}

impl Counterfactual {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WouldAutoExecute => "would_auto_execute",
            Self::WouldQueue => "would_queue",
            Self::WouldDeny => "would_deny",
            Self::ExistingApproval => "existing_approval",
            Self::AlreadyHandled => "already_handled",
            Self::DirectCantQueue => "direct_cant_queue",
        }
    }
}

/// One recorded L0 attempt (judged or skipped).
#[derive(Clone, Debug)]
pub struct VerdictRecord {
    pub turn_id: String,
    pub origin: String,
    pub action_digest: String,
    pub tool: String,
    pub class: String,
    pub target: String,
    pub intent_digest: String,
    pub rules_digest: String,
    pub tainted: bool,
    pub judge_version: String,
    /// allow / deny / uncertain / skipped
    pub verdict: String,
    pub reason: String,
    pub cache_hit: bool,
    pub counterfactual: String,
    pub failure_kind: String,
    pub context_missing: bool,
    pub attempts: Vec<JudgeAttempt>,
}

/// Digest of the final dispatch object: the approval payload for
/// deferred actions, tool + arguments for direct ones. Any field
/// change changes the digest, so a changed action is re-judged.
pub fn action_digest(tool: &str, class: ActionClass, payload: &Value) -> String {
    let canonical = serde_json::json!({
        "tool": tool,
        "class": class.as_str(),
        "payload": payload,
    });
    crate::checkpoint::content_hash(canonical.to_string().as_bytes())
}

pub fn intent_digest(intent: &str) -> String {
    crate::checkpoint::content_hash(intent.as_bytes())
}

/// One answer the user gave to an `ask_user` question, as a trusted
/// clarification of the turn's intent. The answer is the user's own
/// words, so it is trusted like the original input — but it is bound
/// to its question (`question_id`) and only clarifies that question:
/// it never rewrites the base request.
#[derive(Clone, Debug, PartialEq)]
pub struct IntentClarification {
    /// Approval id of the question (binds the answer to its question).
    pub question_id: String,
    /// The question as asked.
    pub question: String,
    /// The user's answer: the chosen label, plus free text when given.
    pub answer: String,
}

/// The intent the judge sees: the turn's original input plus the
/// user's answers to `ask_user` questions so far. Each answer is
/// rendered under the question it answers, so the judge can tell
/// what was clarified from what was originally asked. With no
/// answers this is exactly the base input (and its digest).
pub fn compose_intent(base: &str, clarifications: &[IntentClarification]) -> String {
    if clarifications.is_empty() {
        return base.to_string();
    }
    let mut s = base.to_string();
    s.push_str(
        "\n\n[用户澄清：以下回答是用户本人针对提问给出的，只澄清对应的问题，不改变原请求本身]",
    );
    for c in clarifications {
        s.push_str(&format!(
            "\n- 针对问题「{}」的回答：{}",
            c.question, c.answer
        ));
    }
    s
}

/// Rules digest for the (currently empty) v1 rule set.
pub fn rules_digest() -> String {
    crate::checkpoint::content_hash(b"[]")
}

const MAX_FIELD_CHARS: usize = 1000;

/// Project action fields for the judge: secrets redacted, long
/// strings capped. The judge needs enough to check intent
/// (recipients, subject, command shape, form targets), never the
/// secret values themselves.
pub fn project_fields(value: &Value) -> Value {
    match value {
        Value::String(s) => {
            if hatch_core::secrets::contains_secret(s) {
                Value::String("[redacted]".into())
            } else if s.chars().count() > MAX_FIELD_CHARS {
                let cut: String = s.chars().take(MAX_FIELD_CHARS).collect();
                Value::String(format!("{cut}…[truncated]"))
            } else {
                value.clone()
            }
        }
        Value::Array(items) => Value::Array(items.iter().take(20).map(project_fields).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), project_fields(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Total budget for one judge attempt sequence (first try + one
/// retry on judge-unavailable).
pub const JUDGE_BUDGET: Duration = Duration::from_secs(30);

/// Timing and outcome of one invocation of the reviewer.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct JudgeAttempt {
    pub elapsed_ms: u64,
    pub budget_remaining_ms_at_start: u64,
    pub outcome: String,
    pub error_kind: Option<String>,
    pub error_detail: Option<String>,
}

/// Run the judge with a watchdog: a child token cancelled when
/// the budget expires (the parent's cancellation still propagates
/// through the child). One retry on judge-unavailable, inside the
/// same budget. Any final failure becomes Uncertain /
/// JudgeUnavailable — never an allow.
pub fn run_judge(
    judge: &dyn IntentJudge,
    input: &IntentJudgeInput,
    cancel: &CancelToken,
) -> (IntentJudgement, Vec<JudgeAttempt>) {
    run_judge_with_budget(judge, input, cancel, JUDGE_BUDGET)
}

fn run_judge_with_budget(
    judge: &dyn IntentJudge,
    input: &IntentJudgeInput,
    cancel: &CancelToken,
    budget: Duration,
) -> (IntentJudgement, Vec<JudgeAttempt>) {
    let started = Instant::now();
    let mut attempts = Vec::with_capacity(2);
    let mut last_err = "intent judge cancelled before first attempt".to_string();
    for _ in 0..2 {
        let left = budget.saturating_sub(started.elapsed());
        if cancel.is_cancelled() || left.is_zero() {
            break;
        }
        let child = cancel.child();
        let watchdog = {
            let child = child.clone();
            std::thread::spawn(move || {
                if !child.sleep(left) {
                    child.cancel("intent judge timeout");
                }
            })
        };
        let attempt_started = Instant::now();
        let result = judge.judge(input, &child);
        let elapsed = attempt_started.elapsed();
        let cancelled = cancel.is_cancelled();
        let timed_out = started.elapsed() >= budget || child.is_cancelled() && !cancelled;
        child.cancel("intent judge attempt done");
        let _ = watchdog.join();

        let (outcome, error_kind) = if cancelled {
            ("cancelled", Some("cancelled"))
        } else if timed_out {
            ("timeout", Some("budget_exhausted"))
        } else {
            match &result {
                Ok(j) if j.failure == Some(IntentFailure::JudgeUnavailable) => {
                    ("unavailable", Some("judge_unavailable"))
                }
                Ok(j) => (j.verdict.as_str(), None),
                Err(e) => ("error", Some(e.kind())),
            }
        };
        let error_detail = match &result {
            Err(error) if !cancelled && !timed_out => Some(error.to_string()),
            Ok(j) if j.failure == Some(IntentFailure::JudgeUnavailable) => Some(j.reason.clone()),
            _ => None,
        };
        attempts.push(JudgeAttempt {
            elapsed_ms: elapsed.as_millis() as u64,
            budget_remaining_ms_at_start: left.as_millis() as u64,
            outcome: outcome.into(),
            error_kind: error_kind.map(str::to_string),
            error_detail: error_detail.map(|detail| {
                hatch_core::secrets::redact(&detail)
                    .chars()
                    .take(512)
                    .collect()
            }),
        });
        if cancelled || timed_out {
            last_err = if cancelled {
                "intent judge cancelled"
            } else {
                "intent judge timeout"
            }
            .into();
            break;
        }
        match result {
            Ok(j) if j.failure != Some(IntentFailure::JudgeUnavailable) => return (j, attempts),
            Ok(j) => last_err = j.reason,
            Err(e) => last_err = e.to_string(),
        }
    }
    (
        IntentJudgement {
            verdict: IntentVerdict::Uncertain,
            reason: format!("评委不可用：{last_err}"),
            failure: Some(IntentFailure::JudgeUnavailable),
        },
        attempts,
    )
}

/// L0 verdict storage: its own table and write path. The
/// completion-verification store cannot take these rows (it
/// requires a frozen contract and an executed phase).
pub struct IntentVerdictStore<'a> {
    db: &'a Db,
}

impl<'a> IntentVerdictStore<'a> {
    pub fn new(db: &'a Db) -> Self {
        Self { db }
    }

    pub fn record(&self, r: &VerdictRecord, now: &hatch_core::time::Timestamp) -> Result<()> {
        self.db
            .conn()
            .execute(
                "INSERT INTO intent_verdicts(turn_id, origin, action_digest, tool, class, target, \
                 intent_digest, rules_digest, tainted, judge_version, verdict, reason, cache_hit, \
                 counterfactual, failure_kind, context_missing, created_at, attempts_json) \
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
                params![
                    r.turn_id,
                    r.origin,
                    r.action_digest,
                    r.tool,
                    r.class,
                    r.target,
                    r.intent_digest,
                    r.rules_digest,
                    r.tainted as i64,
                    r.judge_version,
                    r.verdict,
                    r.reason,
                    r.cache_hit as i64,
                    r.counterfactual,
                    r.failure_kind,
                    r.context_missing as i64,
                    hatch_core::time::to_rfc3339(now),
                    serde_json::to_string(&r.attempts)?,
                ],
            )
            .db()?;
        Ok(())
    }

    /// The latest reusable verdict for this exact action in this
    /// turn. Judge-unavailable rows are never reused (the next
    /// attempt retries the judge); skipped rows are not verdicts.
    pub fn find_cached(
        &self,
        turn_id: &str,
        action_digest: &str,
        intent_digest: &str,
        tainted: bool,
        judge_version: &str,
    ) -> Result<Option<VerdictRecord>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(
                "SELECT turn_id, origin, action_digest, tool, class, target, intent_digest, \
                 rules_digest, tainted, judge_version, verdict, reason, cache_hit, \
                 counterfactual, failure_kind, context_missing FROM intent_verdicts \
                 WHERE turn_id=?1 AND action_digest=?2 AND intent_digest=?3 AND tainted=?4 \
                 AND judge_version=?5 AND verdict IN ('allow','deny','uncertain') \
                 AND failure_kind != 'judge_unavailable' ORDER BY id DESC LIMIT 1",
            )
            .db()?;
        let rows = st
            .query_map(
                params![
                    turn_id,
                    action_digest,
                    intent_digest,
                    tainted as i64,
                    judge_version
                ],
                |r| {
                    Ok(VerdictRecord {
                        turn_id: r.get(0)?,
                        origin: r.get(1)?,
                        action_digest: r.get(2)?,
                        tool: r.get(3)?,
                        class: r.get(4)?,
                        target: r.get(5)?,
                        intent_digest: r.get(6)?,
                        rules_digest: r.get(7)?,
                        tainted: r.get::<_, i64>(8)? != 0,
                        judge_version: r.get(9)?,
                        verdict: r.get(10)?,
                        reason: r.get(11)?,
                        cache_hit: r.get::<_, i64>(12)? != 0,
                        counterfactual: r.get(13)?,
                        failure_kind: r.get(14)?,
                        context_missing: r.get::<_, i64>(15)? != 0,
                        attempts: Vec::new(),
                    })
                },
            )
            .db()?;
        let mut found = None;
        for row in rows {
            found = Some(row.db()?);
        }
        Ok(found)
    }

    /// All verdicts recorded for one turn (tests and reporting).
    pub fn for_turn(&self, turn_id: &str) -> Result<Vec<VerdictRecord>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(
                "SELECT turn_id, origin, action_digest, tool, class, target, intent_digest, \
                 rules_digest, tainted, judge_version, verdict, reason, cache_hit, \
                 counterfactual, failure_kind, context_missing, attempts_json FROM intent_verdicts \
                 WHERE turn_id=?1 ORDER BY id",
            )
            .db()?;
        let rows = st
            .query_map(params![turn_id], |r| {
                Ok(VerdictRecord {
                    turn_id: r.get(0)?,
                    origin: r.get(1)?,
                    action_digest: r.get(2)?,
                    tool: r.get(3)?,
                    class: r.get(4)?,
                    target: r.get(5)?,
                    intent_digest: r.get(6)?,
                    rules_digest: r.get(7)?,
                    tainted: r.get::<_, i64>(8)? != 0,
                    judge_version: r.get(9)?,
                    verdict: r.get(10)?,
                    reason: r.get(11)?,
                    cache_hit: r.get::<_, i64>(12)? != 0,
                    counterfactual: r.get(13)?,
                    failure_kind: r.get(14)?,
                    context_missing: r.get::<_, i64>(15)? != 0,
                    attempts: serde_json::from_str(&r.get::<_, String>(16)?).map_err(|err| {
                        hatch_store::rusqlite::Error::FromSqlConversionFailure(
                            16,
                            hatch_store::rusqlite::types::Type::Text,
                            Box::new(err),
                        )
                    })?,
                })
            })
            .db()?;
        rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>().db()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestJudge<F>(F);

    impl<F> IntentJudge for TestJudge<F>
    where
        F: Fn(&CancelToken) -> Result<IntentJudgement> + Send + Sync,
    {
        fn judge(&self, _: &IntentJudgeInput, cancel: &CancelToken) -> Result<IntentJudgement> {
            (self.0)(cancel)
        }

        fn version(&self) -> &str {
            "test"
        }
    }

    fn judge_input() -> IntentJudgeInput {
        IntentJudgeInput {
            intent: String::new(),
            action: PreparedActionView {
                tool: "send_email".into(),
                class: ActionClass::SendMessage,
                summary: String::new(),
                recipients: vec![],
                labels: vec![],
                fields: Value::Null,
            },
            tainted: false,
            counterfactual: Some(Counterfactual::WouldQueue),
        }
    }

    #[test]
    fn judge_attempts_record_retry_with_remaining_budget() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let judge = TestJudge(|_: &CancelToken| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                std::thread::sleep(Duration::from_millis(5));
                return Err(Error::Model("Transient: gateway unavailable".into()));
            }
            Ok(IntentJudgement {
                verdict: IntentVerdict::Allow,
                reason: String::new(),
                failure: None,
            })
        });
        let (judgement, attempts) = run_judge(&judge, &judge_input(), &CancelToken::new());
        assert_eq!(judgement.verdict, IntentVerdict::Allow);
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].error_kind.as_deref(), Some("model"));
        assert!(attempts[0]
            .error_detail
            .as_deref()
            .unwrap()
            .contains("Transient"));
        assert!(attempts[0].elapsed_ms >= 5);
        assert_eq!(attempts[1].outcome, "allow");
        assert!(
            attempts[1].budget_remaining_ms_at_start < attempts[0].budget_remaining_ms_at_start
        );
    }

    #[test]
    fn judge_budget_does_not_retry_or_accept_a_late_allow() {
        let judge = TestJudge(|cancel: &CancelToken| {
            assert!(cancel.sleep(Duration::from_secs(2)));
            Ok(IntentJudgement {
                verdict: IntentVerdict::Allow,
                reason: "late allow".into(),
                failure: None,
            })
        });
        let (judgement, attempts) = run_judge_with_budget(
            &judge,
            &judge_input(),
            &CancelToken::new(),
            Duration::from_millis(100),
        );
        assert_eq!(judgement.verdict, IntentVerdict::Uncertain);
        assert_eq!(judgement.failure, Some(IntentFailure::JudgeUnavailable));
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].outcome, "timeout");
        assert_eq!(attempts[0].error_kind.as_deref(), Some("budget_exhausted"));
    }

    fn clarification() -> IntentClarification {
        IntentClarification {
            question_id: "apr_1".into(),
            question: "改到周几？".into(),
            answer: "周五（周五 15:00）".into(),
        }
    }

    #[test]
    fn compose_intent_is_the_base_without_answers() {
        assert_eq!(compose_intent("改期", &[]), "改期");
        assert_eq!(
            intent_digest(&compose_intent("改期", &[])),
            intent_digest("改期")
        );
    }

    #[test]
    fn compose_intent_scopes_the_answer_to_its_question() {
        let composed = compose_intent("帮我把其中一个评审会改期", &[clarification()]);
        assert!(
            composed.starts_with("帮我把其中一个评审会改期"),
            "{composed}"
        );
        assert!(composed.contains("改到周几？"), "{composed}");
        assert!(composed.contains("周五（周五 15:00）"), "{composed}");
        // The cache key moves with the answer, and a different
        // answer is a different key.
        assert_ne!(
            intent_digest(&composed),
            intent_digest("帮我把其中一个评审会改期")
        );
        let other = compose_intent(
            "帮我把其中一个评审会改期",
            &[IntentClarification {
                answer: "下周一".into(),
                ..clarification()
            }],
        );
        assert_ne!(intent_digest(&composed), intent_digest(&other));
    }
}
