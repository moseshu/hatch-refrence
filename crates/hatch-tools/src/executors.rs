//! Executors run approved actions — and only approved actions.
//!
//! [`execute_approved`] is the one function that performs external effects. It
//! checks the approval status, verifies the payload hash (the user approved
//! *this* content), and goes through the idempotency ledger so a re-run, a
//! double click or a crash never sends the same mail twice.
//!
//! Version binding: an executor whose action depends on a definition that
//! can change between approval and execution (a third-party tool) reports
//! the current version through [`ActionExecutor::current_version`]. The
//! approval payload stores the version the user approved under
//! [`PAYLOAD_VERSION_KEY`]. Before anything runs, the two are compared: a
//! confirmed change or disappearance voids the approval (`invalidated`) and
//! the grants bound to the subject at the version the approval was given
//! for (grants at any other stale version can no longer be used either:
//! [`hatch_policy::GrantStore::usable_for`] refuses them, and a third-party
//! tool's own withdrawal revokes them; a grant given since, for a newer
//! version, is never touched); a definition that cannot be obtained
//! right now fails the approval (`failed`) without falling back to a cached
//! copy. Either way the executor is never called.

use hatch_core::time::Timestamp;
use hatch_core::{CancelToken, Error, Result};
use crate::write_gate::{self, WriteTarget};
use hatch_policy::{ActionLedger, Approval, ApprovalQueue, ApprovalStatus, LedgerState, PolicyConfig, WritePlace};
use hatch_store::Db;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

pub struct ExecContext<'a> {
    pub db: &'a Db,
    pub now: Timestamp,
    pub approval_id: &'a str,
    /// Where the action came from (`chat:<session>`, `triage:<run>`).
    pub origin: &'a str,
    /// Long-running executors (commands, fetches) stop when this fires.
    pub cancel: Option<&'a CancelToken>,
}

/// Payload key holding the version digest the approval was granted for.
pub const PAYLOAD_VERSION_KEY: &str = "approved_version";

/// What an executor can say, right before running, about the definition
/// its action depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CurrentVersion {
    /// The action does not depend on a changeable definition.
    Unbound,
    /// The definition now in effect, freshly obtained from its source.
    /// `subject` names it for grant bindings (`tool:<registry name>`).
    Current { subject: String, digest: String },
    /// The source confirmed the definition no longer exists, or its
    /// current form is not one the user has confirmed.
    Withdrawn { subject: String, reason: String },
    /// The definition could not be obtained or trusted right now
    /// (unreachable, unparsable, identity unknown). Transient: nothing
    /// is concluded about the approval, but nothing may run on a cached copy.
    Unavailable { reason: String },
}

pub trait ActionExecutor: Send + Sync {
    fn kind(&self) -> &'static str;
    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String>;
    /// Where this call writes. An attempt whose end is not known makes other
    /// writes to the same place the user's to decide, whichever executor
    /// makes them (see [`crate::write_gate`]), so there is no default: each
    /// executor has to say. Read-only and local; tells it from `payload`
    /// alone, never from what a third party says about itself.
    fn write_target(&self, payload: &Value) -> WriteTarget;
    /// What decides, besides `payload` and the place, what this call does:
    /// the account it acts as, or the program or service definition it runs.
    /// The user's decision is bound to it, so an approval given under another
    /// one is put before them again. `None` when nothing else does, or when
    /// the payload carries the version approved ([`PAYLOAD_VERSION_KEY`]).
    /// Never a secret itself. Read-only and local.
    fn runs_with(&self, _payload: &Value) -> Option<String> {
        None
    }
    /// Whether the action may run at all right now. An error ends the attempt
    /// before anything is recorded or asked of the outside, and leaves the
    /// approval as it is. Read-only and local. Asked again as the attempt is
    /// admitted.
    fn permitted(&self, _payload: &Value, _ctx: &ExecContext) -> Result<()> {
        Ok(())
    }
    /// Whether this call only reads, so that an attempt that did not work
    /// left nothing behind to look into. Only the executor's own knowledge or
    /// the user's word counts, never what a third party says about itself.
    fn only_reads(&self, _payload: &Value) -> bool {
        false
    }
    /// The current version of the definition this payload's action depends
    /// on, obtained fresh (never from a cache). Read-only: never perform the
    /// action here. The default is [`CurrentVersion::Unbound`].
    fn current_version(&self, _payload: &Value, _ctx: &ExecContext) -> CurrentVersion {
        CurrentVersion::Unbound
    }
    /// The current version again after this executor's own last check
    /// refused right before the effect ([`Error::NotAttempted`]), given what
    /// that check observed. A change it confirmed must be decided — and
    /// recorded — from that observation, not from a fresh reading that may
    /// already show the old state again. The default ignores `observed`
    /// and asks [`ActionExecutor::current_version`].
    fn version_after_refusal(&self, payload: &Value, ctx: &ExecContext, observed: Option<&Value>) -> CurrentVersion {
        let _ = observed;
        self.current_version(payload, ctx)
    }
    /// The side-effect contract this executor declares. The gate's
    /// fallback evidence check keys on it; a dedicated `verify`
    /// override always outranks the contract.
    fn contract(&self) -> crate::verification::EffectContract {
        crate::verification::EffectContract::ExternalEffect
    }
    /// Identity and versions for end-of-turn verification of full
    /// replacements. Actions with independent effects use the default.
    fn state_replacement(&self, _payload: &Value) -> Option<crate::verification::StateReplacement> {
        None
    }
    /// Operation identity used to validate an explicit link between two
    /// proposals: a correction (`corrects_approval`), which files a
    /// resubmission into an earlier failed approval's retry chain, and a
    /// revision of a pending one. Either is accepted only when both resolve
    /// to the same identity. It never links calls on its own; `None`
    /// disables both.
    fn correction_target(&self, _payload: &Value) -> Option<Vec<String>> {
        None
    }
    /// The [`crate::Tool::subject`] of the tool that made this payload, for
    /// executors that run many tools; `None` where nothing tells.
    fn tool_subject(&self, _payload: &Value) -> Option<String> {
        None
    }
    /// Independent read-only check. Never execute the action from here.
    fn verify(
        &self,
        payload: &Value,
        receipt: &str,
        _ctx: &ExecContext,
    ) -> Result<crate::verification::EvidenceCheck> {
        Ok(crate::verification::verify_by_contract(
            self.contract(),
            self.kind(),
            payload,
            receipt,
        ))
    }
    /// Typed observed fields for cross-step acceptance (L2): the same
    /// independent readback as `verify`, projected to named fields
    /// (`event.starts_at`, `mail.meeting_time`, …). Read-only; never
    /// execute the action from here. The default observes nothing —
    /// a missing field makes L2 `Ambiguous`, never a guess. Only
    /// called for steps a frozen acceptance predicate references.
    fn observe(
        &self,
        _payload: &Value,
        _receipt: &str,
        _ctx: &ExecContext,
    ) -> Result<std::collections::BTreeMap<String, Value>> {
        Ok(Default::default())
    }
}

/// The ledger of the process this one works for. A sub-agent's process has a
/// database of its own and cannot see what else is open in the conversation,
/// so its writes are admitted there as well.
pub trait Upstream: Send + Sync {
    /// Ask before `a`, as recorded in `db`, sends anything. The inner error
    /// says why it may not.
    fn admit(&self, db: &Db, a: &Approval, place: &WritePlace) -> Result<std::result::Result<(), String>>;
    /// Tell how the attempt admitted for `a` ended, as recorded in `db`.
    fn ended(&self, db: &Db, a: &Approval);
}

#[derive(Default, Clone)]
pub struct ExecutorRegistry {
    map: HashMap<String, Arc<dyn ActionExecutor>>,
    upstream: Option<Arc<dyn Upstream>>,
    policy: PolicyConfig,
}

impl ExecutorRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, e: Arc<dyn ActionExecutor>) -> Self {
        self.map.insert(e.kind().to_string(), e);
        self
    }

    /// Have every write admitted by `upstream` too.
    pub fn with_upstream(mut self, upstream: Arc<dyn Upstream>) -> Self {
        self.upstream = Some(upstream);
        self
    }

    /// Run nothing `policy` forbids, whenever it was approved.
    pub fn with_policy(mut self, policy: PolicyConfig) -> Self {
        self.policy = policy;
        self
    }

    pub fn upstream(&self) -> Option<Arc<dyn Upstream>> {
        self.upstream.clone()
    }

    pub fn get(&self, kind: &str) -> Option<Arc<dyn ActionExecutor>> {
        self.map.get(kind).cloned()
    }
}

// ------------------------------------------------------------- execution

#[derive(Clone, Debug, PartialEq)]
pub enum ExecOutcome {
    Executed(String),
    /// Ledger shows it already happened; nothing was repeated.
    AlreadyDone(String),
    /// A previous attempt crashed mid-flight; refusing to guess.
    Ambiguous(String),
    Failed(String),
    /// The definition the approval was granted for changed or disappeared
    /// before execution: the approval is void and nothing ran.
    Invalidated(String),
    /// What the user agreed to is no longer how things stand (see
    /// [`crate::write_gate`]): the approval is pending again, shown with
    /// what changed, and nothing ran.
    Reconfirm(String),
}

/// Why the final admission let an attempt not begin.
enum Refusal {
    Void(String),
    Reconfirm(String),
    Tampered,
}

/// Version check result inside [`execute_approved_with`].
enum VersionGate {
    Proceed,
    /// `stale`: the version the approval was given for, now known not to
    /// be current; grants bound to `subject` at exactly that version lose
    /// their consent with it.
    Void { subject: Option<String>, stale: Option<String>, note: String },
    Unavailable(String),
}

fn version_gate(exec: &dyn ActionExecutor, payload: &Value, ctx: &ExecContext) -> VersionGate {
    gate_for(exec.current_version(payload, ctx), payload)
}

/// Compare a current version with the one `payload` was approved at.
fn gate_for(current: CurrentVersion, payload: &Value) -> VersionGate {
    let approved = payload.get(PAYLOAD_VERSION_KEY).and_then(Value::as_str);
    match current {
        CurrentVersion::Unbound => VersionGate::Proceed,
        CurrentVersion::Unavailable { reason } => VersionGate::Unavailable(format!(
            "执行前无法取得可信的定义（{reason}），未用缓存定义执行，也未发出调用"
        )),
        CurrentVersion::Withdrawn { subject, reason } => VersionGate::Void {
            note: format!("审批已失效：{reason}；未执行"),
            subject: Some(subject),
            stale: approved.map(str::to_string),
        },
        CurrentVersion::Current { subject, digest } => match approved {
            Some(v) if v == digest => VersionGate::Proceed,
            Some(v) => VersionGate::Void {
                note: format!(
                    "审批已失效：{subject} 的定义在审批后发生变化（{} → {}）；未执行",
                    hatch_core::digest::short(v),
                    hatch_core::digest::short(&digest)
                ),
                subject: Some(subject),
                stale: Some(v.to_string()),
            },
            None => VersionGate::Void {
                note: format!("审批已失效：审批未记录 {subject} 的定义版本，无法确认与当时所见一致；未执行"),
                subject: None,
                stale: None,
            },
        },
    }
}

/// Execute one approved action through the idempotency ledger.
pub fn execute_approved(
    db: &Db,
    reg: &ExecutorRegistry,
    approval_id: &str,
    now: &Timestamp,
) -> Result<ExecOutcome> {
    execute_approved_with(db, reg, approval_id, now, None)
}

/// [`execute_approved`] with a cancel token. Cancellation *before* the action
/// starts returns `Error::Cancelled` and leaves the approval approved (it can
/// be executed later); once started, the executor decides how to stop and
/// reports what happened.
pub fn execute_approved_with(
    db: &Db,
    reg: &ExecutorRegistry,
    approval_id: &str,
    now: &Timestamp,
    cancel: Option<&CancelToken>,
) -> Result<ExecOutcome> {
    let outcome = execute_approved_inner(db, reg, approval_id, now, cancel)?;
    // The plan step this approval holds records what its action did, read
    // from the approval and its ledger entry with the shared rule (an
    // error reply is uncertain, not done; a refusal before the attempt
    // frees the step).
    hatch_policy::StepClaims::new(db).settle_from_approval(approval_id, now)?;
    Ok(outcome)
}

fn execute_approved_inner(
    db: &Db,
    reg: &ExecutorRegistry,
    approval_id: &str,
    now: &Timestamp,
    cancel: Option<&CancelToken>,
) -> Result<ExecOutcome> {
    if let Some(c) = cancel {
        c.check()?;
    }
    let q = ApprovalQueue::new(db);
    let a = q.get(approval_id)?;
    if a.status != ApprovalStatus::Approved {
        return Err(Error::Invalid(format!(
            "approval {approval_id} is {}, not approved",
            a.status.as_str()
        )));
    }
    if !a.payload_intact() {
        q.mark_failed(
            approval_id,
            "payload hash mismatch — content changed after review",
            now,
        )?;
        return Ok(ExecOutcome::Failed(
            "payload changed after review; not executed".into(),
        ));
    }
    let Some(exec) = reg.get(&a.kind) else {
        // An attempt that never reported back may have taken effect, also
        // when what made it is gone.
        if ActionLedger::new(db).status(&a.idempotency_key)?.as_deref() == Some("in_progress") {
            let msg = "上一次执行在中途中断，无法确认是否已经生效；现在也没有能执行它的功能，请人工核查";
            q.mark_needs_review(approval_id, msg, now)?;
            return Ok(ExecOutcome::Ambiguous(msg.into()));
        }
        q.mark_failed(approval_id, "no executor configured", now)?;
        return Ok(ExecOutcome::Failed(format!("no executor for {}", a.kind)));
    };
    // An approval proposed under a plan step carries that plan version's
    // authority, checked once more right before the effect: a plan that
    // changed or lost its approval since voids it, whoever runs it.
    if let Some(why) = hatch_policy::step_claims::void_if_stale(db, approval_id, now)? {
        return Ok(ExecOutcome::Invalidated(format!("授权依据已失效：{why}")));
    }
    hatch_core::audit::json("executor.payload", &a.payload);
    let ledger = ActionLedger::new(db);
    let ctx = ExecContext {
        db,
        now: *now,
        approval_id,
        origin: &a.origin,
        cancel,
    };
    // Version binding, before the ledger records an attempt: nothing has
    // been sent yet, so a refusal here is definite. An attempt already on
    // the ledger keeps its own outcome below.
    let attempted = matches!(
        ledger.status(&a.idempotency_key)?.as_deref(),
        Some("done" | "reported_error" | "in_progress")
    );
    if !attempted {
        // Forbidden since it was proposed: no approval lifts that.
        if exec.tool_subject(&a.payload).is_some_and(|tool| reg.policy.forbids(&tool)) {
            let why = "该工具已被配置禁止使用";
            q.invalidate(approval_id, why, now)?;
            db.audit(&a.origin, "approval_forbidden", &format!("{approval_id} — {why}"))?;
            return Ok(ExecOutcome::Invalidated(format!("授权依据已失效：{why}")));
        }
        exec.permitted(&a.payload, &ctx)?;
        if let Some(outcome) = apply_version_gate(db, &a, version_gate(&*exec, &a.payload, &ctx), now)? {
            return Ok(outcome);
        }
    }
    // Final admission, after everything that may take time or read the
    // outside (the version gate above): in one transaction, the approval
    // must still be approved, the plan version it was proposed under must
    // still authorize it, and the attempt is recorded on the ledger. A
    // plan that changed or lost its approval while the gate ran voids the
    // approval here, before anything is sent. Once the transaction commits
    // the attempt is the executor's: a cancellation from then on is the
    // executor's to honour and report, and a process lost from then on
    // leaves the ledger `in_progress`, which a later run reads as unknown
    // (needs review), never as "not sent".
    if let Some(c) = cancel {
        c.check()?;
    }
    let admitted = db.transaction(|_| {
        let current = q.get(approval_id)?;
        if current.status != ApprovalStatus::Approved {
            return Ok(Err(current.status));
        }
        if let Some(why) = hatch_policy::step_claims::void_if_stale(db, approval_id, now)? {
            return Ok(Ok(Err(Refusal::Void(why))));
        }
        if current.payload_hash != a.payload_hash || !current.payload_intact() {
            return Ok(Ok(Err(Refusal::Tampered)));
        }
        let mut place = None;
        if !attempted {
            exec.permitted(&a.payload, &ctx)?;
            // Another attempt at the same operation may have run since the
            // user agreed to this one. Checked where the attempt is recorded,
            // so of several waiting side by side only one can go first.
            if let Some(why) = q.overtaken(approval_id)? {
                q.invalidate(approval_id, &why, now)?;
                db.audit(&a.origin, "approval_overtaken", &format!("{approval_id} — {why}"))?;
                return Ok(Ok(Err(Refusal::Void(why))));
            }
            // So may another write to the same place, which nobody said is
            // this operation. Whether the user knew of it when they agreed
            // is checked here too.
            place = match write_gate::admit(db, reg, &current, now)? {
                Ok(place) => place,
                Err(why) => return Ok(Ok(Err(Refusal::Reconfirm(why)))),
            };
        }
        Ok(Ok(Ok((ledger.begin(&a.idempotency_key, &a.kind, now)?, place))))
    })?;
    let (state, place) = match admitted {
        Ok(Ok(admitted)) => admitted,
        Ok(Err(Refusal::Void(why))) => return Ok(ExecOutcome::Invalidated(format!("授权依据已失效：{why}"))),
        Ok(Err(Refusal::Reconfirm(why))) => return Ok(ExecOutcome::Reconfirm(why)),
        Ok(Err(Refusal::Tampered)) => {
            q.mark_failed(approval_id, "payload hash mismatch — content changed after review", now)?;
            return Ok(ExecOutcome::Failed("payload changed after review; not executed".into()));
        }
        Err(ApprovalStatus::Invalidated) => {
            return Ok(ExecOutcome::Invalidated(format!(
                "approval {approval_id} was invalidated before it ran"
            )))
        }
        Err(status) => {
            return Err(Error::Invalid(format!(
                "approval {approval_id} is {}, not approved",
                status.as_str()
            )))
        }
    };
    match state {
        LedgerState::AlreadyDone(r) => {
            q.mark_executed(approval_id, &format!("already done earlier: {r}"), now)?;
            Ok(ExecOutcome::AlreadyDone(r))
        }
        LedgerState::InProgress => {
            // A previous attempt opened the ledger entry and never
            // closed it: the action may already have taken effect.
            // Refuse to guess, and record it as needing human
            // reconciliation — not as a definite failure.
            let msg =
                "上一次执行在中途中断，无法确认是否已经生效；为避免重复发送，未重试，请人工核查";
            q.mark_needs_review(approval_id, msg, now)?;
            Ok(ExecOutcome::Ambiguous(msg.into()))
        }
        LedgerState::Fresh => {
            // Admitted here; where this process works for another one, there
            // too, as the last thing before the effect.
            let upstream = place.as_ref().and_then(|place| Some((reg.upstream()?, place)));
            if let Some((upstream, place)) = &upstream {
                let refused = match upstream.admit(db, &a, place) {
                    Ok(Ok(())) => None,
                    Ok(Err(why)) => Some(why),
                    Err(e) => Some(format!("无法在共享账本登记这次执行（{e}）")),
                };
                if let Some(why) = refused {
                    ledger.fail(&a.idempotency_key, &why, now)?;
                    let why = format!("需要用户确认：{why}");
                    write_gate::send_back(db, approval_id, &[write_gate::Risk::elsewhere(&why)], &why, now)?;
                    upstream.ended(db, &q.get(approval_id)?);
                    return Ok(ExecOutcome::Reconfirm(why));
                }
            }
            let outcome = finish_attempt(db, &*exec, &a, &ctx, now);
            if let Some((upstream, _)) = &upstream {
                upstream.ended(db, &q.get(approval_id)?);
            }
            outcome
        }
    }
}

/// Carry out the attempt just admitted for `a`, and record how it ended.
fn finish_attempt(
    db: &Db,
    exec: &dyn ActionExecutor,
    a: &Approval,
    ctx: &ExecContext,
    now: &Timestamp,
) -> Result<ExecOutcome> {
    let q = ApprovalQueue::new(db);
    let ledger = ActionLedger::new(db);
    let approval_id = a.id.as_str();
    let result = exec.execute(&a.payload, ctx);
    if let Some(why) = read_failure(&result).filter(|_| exec.only_reads(&a.payload)) {
        // Nothing can have changed: the attempt is closed, and
        // nobody has to look into it.
        let why = format!("没有读到结果，可以重新读取：{why}");
        ledger.fail(&a.idempotency_key, &why, now)?;
        q.mark_failed(approval_id, &why, now)?;
        return Ok(ExecOutcome::Failed(why));
    }
    match result {
        Ok(r) => {
            // A reply that is itself an error envelope (an MCP
            // `isError` result) is the supplier reporting a failure.
            // That is no proof nothing changed (a batch may fail after
            // its first item), so the attempt is not reopened: it is
            // recorded, once, as a reported error. A later identical
            // proposal stays handled; only a correction the user
            // reviews (`corrects`) may follow it, decided on this
            // record, never on what a receipt's text seems to say.
            // The approval shows as executed (it ran), with the reply.
            if crate::dispatch_facts::output_reports_error(&r, hatch_core::Trust::Untrusted) {
                ledger.reported_error(&a.idempotency_key, &r, now)?;
            } else {
                ledger.complete(&a.idempotency_key, &r, now)?;
            }
            q.mark_executed(approval_id, &r, now)?;
            Ok(ExecOutcome::Executed(r))
        }
        Err(hatch_core::Error::UnknownOutcome(msg)) => {
            // The supplier's answer does not say whether the
            // action happened. Leave the ledger entry
            // `in_progress` (a later attempt reports Ambiguous
            // instead of retrying) and the approval awaiting
            // human reconciliation — never record it as done,
            // and never as a definite failure.
            q.mark_needs_review(approval_id, &msg, now)?;
            Ok(ExecOutcome::Ambiguous(msg))
        }
        Err(hatch_core::Error::NotAttempted { reason: msg, observed }) => {
            // The executor's last check refused before anything was
            // sent. Close the attempt first (a later one starts fresh,
            // and recording a withdrawal now voids this approval rather
            // than flagging it as possibly sent), then decide from what
            // that check observed, exactly as the gate before the
            // attempt would: a confirmed change voids the approval and
            // the grants bound to the old version for good; an unknown
            // one fails it. If the version is current after all, this
            // attempt still did not run: it fails, to be retried.
            ledger.fail(&a.idempotency_key, &msg, now)?;
            db.audit(&a.origin, "approval_not_attempted", &format!("{approval_id} — {msg}"))?;
            let current = exec.version_after_refusal(&a.payload, ctx, observed.as_ref());
            match apply_version_gate(db, a, gate_for(current, &a.payload), now)? {
                Some(outcome) => Ok(outcome),
                None => {
                    let msg = format!("执行前最后核对未通过（{msg}），未发出调用");
                    q.mark_failed(approval_id, &msg, now)?;
                    Ok(ExecOutcome::Failed(msg))
                }
            }
        }
        Err(e) => {
            // An error from inside the executor is no proof nothing
            // changed (a batch may fail after its first item, a
            // partial failure says so outright): the attempt is
            // recorded as a reported error, so it is neither retried
            // as a fresh attempt nor read as "not run". Only the
            // executor's explicit "not attempted" (above) closes it
            // as failed.
            ledger.reported_error(&a.idempotency_key, &e.to_string(), now)?;
            q.mark_failed(approval_id, &e.to_string(), now)?;
            Ok(ExecOutcome::Failed(e.to_string()))
        }
    }
}

/// Why a call did not work, taking it for one that only reads. `None` when it
/// did, or when it never went out: what kept it back is decided on elsewhere.
fn read_failure(result: &Result<String>) -> Option<String> {
    match result {
        Ok(r) => crate::dispatch_facts::output_reports_error(r, hatch_core::Trust::Untrusted).then(|| r.clone()),
        Err(Error::NotAttempted { .. } | Error::Cancelled(_)) => None,
        Err(e) => Some(e.to_string()),
    }
}

/// Act on a version check for an approval with nothing sent yet: `None` to
/// proceed; otherwise the approval is failed (version unknown right now) or
/// invalidated together with the grants bound to the subject at the
/// version it was given for (change confirmed), and the outcome is
/// returned. Grants bound at any other version are left alone: this runs
/// after the version was read, and another process may have confirmed a
/// newer version and granted consent for it meanwhile. Shared by the
/// check before an attempt and the one after an executor's last-moment
/// refusal ([`hatch_core::Error::NotAttempted`]), so both decide alike.
fn apply_version_gate(db: &Db, a: &Approval, gate: VersionGate, now: &Timestamp) -> Result<Option<ExecOutcome>> {
    let q = ApprovalQueue::new(db);
    match gate {
        VersionGate::Proceed => Ok(None),
        VersionGate::Unavailable(msg) => {
            db.audit(&a.origin, "approval_version_unavailable", &format!("{} — {msg}", a.id))?;
            q.mark_failed(&a.id, &msg, now)?;
            Ok(Some(ExecOutcome::Failed(msg)))
        }
        VersionGate::Void { subject, stale, note } => {
            db.audit(&a.origin, "approval_version_void", &format!("{} — {note}", a.id))?;
            // Checking the version may itself have withdrawn the tool,
            // which already invalidates its pending and approved calls.
            if q.get(&a.id)?.status != ApprovalStatus::Invalidated {
                q.invalidate(&a.id, &note, now)?;
            }
            // Grants bound to the version this approval was given for lose
            // their consent with it; a grant bound at a newer version was
            // given after that version stopped being current, and stays.
            if let (Some(subject), Some(stale)) = (subject, stale) {
                hatch_policy::GrantStore::new(db).invalidate_subject_where(
                    &subject,
                    |bound| bound == stale,
                    "审批时的定义已变化或已撤下",
                )?;
            }
            Ok(Some(ExecOutcome::Invalidated(note)))
        }
    }
}
