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

use chrono::{DateTime, Utc};
use hatch_connectors::{CalendarRepo, Event, MailSender, OutgoingMail};
use hatch_core::time::{fmt_local, Timestamp};
use hatch_core::{CancelToken, Error, Result};
use hatch_policy::{ActionLedger, ApprovalQueue, ApprovalStatus, LedgerState};
use hatch_store::Db;
use serde::{Deserialize, Serialize};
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

#[derive(Default, Clone)]
pub struct ExecutorRegistry {
    map: HashMap<String, Arc<dyn ActionExecutor>>,
}

impl ExecutorRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, e: Arc<dyn ActionExecutor>) -> Self {
        self.map.insert(e.kind().to_string(), e);
        self
    }

    pub fn get(&self, kind: &str) -> Option<Arc<dyn ActionExecutor>> {
        self.map.get(kind).cloned()
    }
}

// ------------------------------------------------------------------ email

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EmailPayload {
    pub to: Vec<String>,
    pub subject: String,
    pub body: String,
    #[serde(default)]
    pub in_reply_to: Option<String>,
    #[serde(default)]
    pub references: Vec<String>,
}

impl EmailPayload {
    pub fn preview(&self) -> String {
        let mut s = format!("收件人: {}\n主题: {}\n", self.to.join(", "), self.subject);
        if let Some(r) = &self.in_reply_to {
            s.push_str(&format!("回复: {r}\n"));
        }
        s.push_str("----------------------------------------\n");
        s.push_str(&self.body);
        s
    }
}

pub struct SendEmailExecutor {
    sender: Arc<dyn MailSender>,
    from: String,
}

impl SendEmailExecutor {
    pub fn new(sender: Arc<dyn MailSender>, from: &str) -> Self {
        SendEmailExecutor {
            sender,
            from: from.to_string(),
        }
    }
}

impl ActionExecutor for SendEmailExecutor {
    fn verify(
        &self,
        payload: &Value,
        receipt: &str,
        ctx: &ExecContext,
    ) -> Result<crate::verification::EvidenceCheck> {
        crate::evidence_readers::mail(self.sender.as_ref(), &self.from, payload, receipt, ctx)
    }

    fn observe(
        &self,
        payload: &Value,
        receipt: &str,
        ctx: &ExecContext,
    ) -> Result<std::collections::BTreeMap<String, Value>> {
        crate::evidence_readers::mail_fields(self.sender.as_ref(), payload, receipt, ctx)
    }

    fn kind(&self) -> &'static str {
        "send_email"
    }

    fn execute(&self, payload: &Value, _ctx: &ExecContext) -> Result<String> {
        let p: EmailPayload = serde_json::from_value(payload.clone())?;
        if p.to.is_empty() {
            return Err(Error::Invalid("email has no recipients".into()));
        }
        if hatch_core::secrets::contains_secret(&format!("{} {}", p.subject, p.body)) {
            return Err(Error::SecretRejected(
                "email body contains secret material".into(),
            ));
        }
        let id = self.sender.send(&OutgoingMail {
            from: self.from.clone(),
            to: p.to.clone(),
            subject: p.subject,
            body: p.body,
            in_reply_to: p.in_reply_to,
            references: p.references,
        })?;
        Ok(format!("sent {id} to {}", p.to.join(", ")))
    }
}

// --------------------------------------------------------------- calendar

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EventPayload {
    pub uid: String,
    pub title: String,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    #[serde(default)]
    pub location: String,
    /// Google Calendar guests (real addresses, resolved at execution
    /// time from the approved plan — the model only ever saw codes).
    /// Empty for local events and for guest-less Google events.
    #[serde(default)]
    pub attendees: Vec<String>,
    /// Which calendar: "local" (default; old rows have no field) or
    /// "google" (the real Google Calendar, primary).
    #[serde(default)]
    pub calendar: String,
}

impl EventPayload {
    pub fn preview(&self, tz: &chrono_tz::Tz) -> String {
        let location = if self.location.is_empty() {
            "(未指定)"
        } else {
            &self.location
        };
        let mut s = if self.calendar == "google" {
            // The preview must say where the event goes: a Google
            // event notifies its guests, a local one does not.
            let guests = if self.attendees.is_empty() {
                "(无)".to_string()
            } else {
                self.attendees.join(", ")
            };
            format!(
                "新建日程（Google 日历 primary）: {}\n时间: {} — {}\n地点: {}\n嘉宾: {}",
                self.title,
                fmt_local(&self.starts_at, tz),
                fmt_local(&self.ends_at, tz),
                location,
                guests
            )
        } else {
            format!(
                "新建日程: {}\n时间: {} — {}\n地点: {}",
                self.title,
                fmt_local(&self.starts_at, tz),
                fmt_local(&self.ends_at, tz),
                location
            )
        };
        if self.calendar == "google" {
            s.push_str(if self.attendees.is_empty() {
                "\n通知: 无嘉宾，不发送通知"
            } else {
                "\n通知: 将通过邮件通知嘉宾"
            });
        }
        s
    }
}

pub struct CreateEventExecutor;

impl ActionExecutor for CreateEventExecutor {
    fn verify(
        &self,
        payload: &Value,
        _receipt: &str,
        ctx: &ExecContext,
    ) -> Result<crate::verification::EvidenceCheck> {
        crate::evidence_readers::local_event(payload, ctx)
    }

    fn observe(
        &self,
        payload: &Value,
        _receipt: &str,
        ctx: &ExecContext,
    ) -> Result<std::collections::BTreeMap<String, Value>> {
        crate::evidence_readers::local_event_fields(payload, ctx)
    }

    fn kind(&self) -> &'static str {
        "create_event"
    }

    /// The one calendar this executor writes: the on-device store. Which
    /// event a proposal means is what the caller's explicit reference
    /// says; its title and time are content, and a revision may change
    /// them. Rows from before the field existed were local.
    fn correction_target(&self, payload: &Value) -> Option<Vec<String>> {
        match payload.get("calendar") {
            None => {}
            Some(c) if matches!(c.as_str(), Some("" | "local")) => {}
            Some(_) => return None,
        }
        Some(vec!["create_event".into(), "local".into()])
    }

    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
        let p: EventPayload = serde_json::from_value(payload.clone())?;
        // Re-check the slot at execution time (after approval, right
        // before the effect): the calendar may have changed since the
        // preview. A *different* event overlapping the slot refuses
        // the create instead of double-booking — the user picks
        // another time. The same uid is this event itself (a
        // re-execution of the same approved action), so it never
        // counts as a conflict: the upsert below is idempotent.
        let clash = CalendarRepo::new(ctx.db)
            .conflicts(&p.starts_at, &p.ends_at)?
            .into_iter()
            .find(|e| e.uid != p.uid);
        if let Some(e) = clash {
            return Err(Error::not_attempted(format!(
                "时段冲突：{}–{} 已有日程《{}》，不会重复建日程；请另选时间",
                hatch_core::time::to_rfc3339(&e.starts_at),
                hatch_core::time::to_rfc3339(&e.ends_at),
                e.title
            )));
        }
        CalendarRepo::new(ctx.db).upsert(&Event {
            uid: p.uid.clone(),
            title: p.title.clone(),
            starts_at: p.starts_at,
            ends_at: p.ends_at,
            location: p.location,
            source: "hatch".into(),
            attendees: p.attendees.clone(),
        })?;
        Ok(format!("event {} created ({})", p.uid, p.title))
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
            return Ok(Ok(Err(why)));
        }
        Ok(Ok(Ok(ledger.begin(&a.idempotency_key, &a.kind, now)?)))
    })?;
    let state = match admitted {
        Ok(Ok(state)) => state,
        Ok(Err(why)) => return Ok(ExecOutcome::Invalidated(format!("授权依据已失效：{why}"))),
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
        LedgerState::Fresh => match exec.execute(&a.payload, &ctx) {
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
                let current = exec.version_after_refusal(&a.payload, &ctx, observed.as_ref());
                match apply_version_gate(db, &a, gate_for(current, &a.payload), now)? {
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
        },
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
fn apply_version_gate(db: &Db, a: &hatch_policy::Approval, gate: VersionGate, now: &Timestamp) -> Result<Option<ExecOutcome>> {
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

#[cfg(test)]
#[path = "../tests/unit/executors.rs"]
mod tests;
