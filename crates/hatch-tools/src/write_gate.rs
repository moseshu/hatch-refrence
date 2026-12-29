//! T09a: a write that may repeat one nobody knows the end of.
//!
//! Which earlier call a new one repeats is not something the model can be
//! asked, nor something a tool's name or description tells. What can be told
//! is where a write goes: its executor declares that for every payload
//! ([`WriteTarget`]). So while a write of a conversation is open (see
//! `hatch_policy::open_writes`), another one to the same place, through
//! whatever tool and with whatever arguments, is the user's to decide:
//!
//! | the earlier write | another one to the same place |
//! |---|---|
//! | is running | waits until that has ended |
//! | has no known outcome | only as another operation the user accepts the risk of |
//! | took effect, the user found | the same, for the same arguments |
//! | reported an error | asks the user, for the same arguments or through another tool |
//!
//! Where a place cannot be told, writes of the same kind or class count as
//! going there. Reads, other places and other conversations are not held.
//!
//! What an error holds back is released by the request itself being done, as
//! a correction the user agreed to or by the same tool word for word, or by
//! the user finding out how it ended; never by some other write that went
//! well, not even one with the same arguments.
//!
//! While one attempt at an operation waits for the user, no other tool may
//! put a second one beside it (see [`awaiting_decision`]): the user is asked
//! once, and being kept waiting is no reason to look for another way in.
//!
//! Where a write did not go through, a tool that says of itself that it does
//! without approval is not even proposed as the next one (see [`way_around`]).
//!
//! The question is asked when a write is proposed, and again in the
//! transaction that admits an attempt, against what the user was shown.

use crate::dispatch_facts::writes;
use crate::executors::ExecutorRegistry;
use hatch_core::time::Timestamp;
use hatch_core::{ids, Error, Result};
use hatch_policy::approvals::hash_payload;
use hatch_policy::{reconciliation, AUTO_REASON};
use hatch_policy::{ActionClass, ActionLedger, Approval, ApprovalQueue, ApprovalStatus, NewApproval, OpenState, OpenWrite, ShownRisk, WritePlace};
use hatch_store::Db;
use serde_json::Value;

/// Where one call of an executor writes.
#[derive(Clone, Debug, PartialEq)]
pub enum WriteTarget {
    /// It changes nothing outside this process.
    Nothing,
    /// It writes to `place`: the service, account, file or directory, named
    /// alike by every executor that can write there. `arguments` are what
    /// the action does there, without the tool's name or anything only the
    /// runtime put into the payload.
    At { place: Vec<String>, arguments: Value },
    /// It writes, but this payload does not tell where.
    Unclear,
}

impl WriteTarget {
    /// A write of `arguments` to the place these parts name; unclear when
    /// one of them is empty.
    pub fn at(place: &[&str], arguments: Value) -> WriteTarget {
        if place.iter().any(|part| part.trim().is_empty()) {
            return WriteTarget::Unclear;
        }
        WriteTarget::At { place: place.iter().map(|part| part.trim().to_string()).collect(), arguments }
    }
}

/// The part of `payload` that says what the action does: without the keys
/// the runtime adds to any payload.
pub(crate) fn business(payload: &Value) -> Value {
    let mut payload = payload.clone();
    if let Some(map) = payload.as_object_mut() {
        map.remove(crate::verification::PAYLOAD_CORRECTS_KEY);
        map.remove(crate::executors::PAYLOAD_VERSION_KEY);
    }
    payload
}

/// Where a write of this kind and payload goes, as its executor tells it.
/// `None` when it does not write.
pub fn place_of(executors: &ExecutorRegistry, kind: &str, class: ActionClass, payload: &Value) -> Option<WritePlace> {
    if !writes(class) {
        return None;
    }
    let (place, arguments) = match executors.get(kind).map(|exec| exec.write_target(payload)) {
        Some(WriteTarget::Nothing) => return None,
        Some(WriteTarget::At { place, arguments }) => (Some(place), arguments),
        Some(WriteTarget::Unclear) | None => (None, business(payload)),
    };
    Some(WritePlace { place, arguments_hash: hash_payload(&arguments) })
}

/// What the user's decision on a write to `place` is bound to besides its
/// payload: the conversation it is made for, the place, and what the
/// executor runs it with. `None` when no executor is there to tell.
fn basis_of(db: &Db, executors: &ExecutorRegistry, write: &Write, payload: &Value) -> Result<Option<String>> {
    let Write { kind, origin, place, .. } = *write;
    let Some(exec) = executors.get(kind) else {
        return Ok(None);
    };
    // Becoming known, or disputed, is a change too.
    let source = ApprovalQueue::new(db).source_of(origin)?.unwrap_or_default();
    let place_told = serde_json::to_string(&place.place)?;
    let runs_with = exec.runs_with(payload).unwrap_or_default();
    Ok(Some(ids::digest(&[kind, &source, &place_told, &place.arguments_hash, &runs_with])))
}

/// What one proposed write means as things stand now, to be put before the
/// user with its approval.
pub(crate) struct Outlook {
    pub(crate) risks: Vec<Risk>,
    basis: Option<String>,
}

impl Outlook {
    /// Of `proposal`, which has no approval yet.
    pub(crate) fn of(db: &Db, executors: &ExecutorRegistry, proposal: &NewApproval) -> Result<Outlook> {
        let NewApproval { kind, class, payload, origin, .. } = proposal;
        let Some(place) = place_of(executors, kind, *class, payload) else {
            return Ok(Outlook { risks: Vec::new(), basis: None });
        };
        let write = Write { kind, class: *class, origin, id: None, place: &place, payload };
        Ok(Outlook {
            risks: risks(db, Some(executors), &write)?,
            basis: basis_of(db, executors, &write, payload)?,
        })
    }

    /// A risk can cover *different* requests sent to the same service.
    /// Suppress only a known repeat, comparing executor-normalized inputs.
    pub(crate) fn repeated_error<'a>(
        &'a self, q: &ApprovalQueue, executors: &ExecutorRegistry, proposal: &NewApproval,
    ) -> Result<Option<&'a str>> {
        for risk in &self.risks {
            if risk.kind != RiskKind::Earlier(OpenState::ReportedError) {
                continue;
            }
            let Some(at) = place_of(executors, &proposal.kind, proposal.class, &proposal.payload) else {
                continue;
            };
            let prior = q.get(&risk.about)?;
            let earlier = q.write_place(&risk.about)?.or_else(|| {
                place_of(executors, &prior.kind, prior.class, &prior.payload)
            });
            if earlier.as_ref() == Some(&at) && (at.place.is_some() || prior.kind == proposal.kind) {
                return Ok(Some(&risk.about));
            }
        }
        Ok(None)
    }

    /// Put it on record with the new approval `id`. Call it in the
    /// transaction that creates that.
    pub(crate) fn record(&self, q: &ApprovalQueue, id: &str, now: &Timestamp) -> Result<()> {
        if let Some(basis) = &self.basis {
            q.bind_basis(id, basis, now)?;
        }
        if !self.risks.is_empty() {
            show(q, id, &self.risks, now)?;
        }
        Ok(())
    }
}

/// A write about to be proposed or admitted.
pub struct Write<'a> {
    pub kind: &'a str,
    pub class: ActionClass,
    pub origin: &'a str,
    /// Its own approval, once it has one.
    pub id: Option<&'a str>,
    pub place: &'a WritePlace,
    pub payload: &'a Value,
}

/// Why a write needs the user, whatever a grant or the autonomy allows.
#[derive(Clone, Debug, PartialEq)]
pub struct Risk {
    /// The earlier write, by approval id; the origin itself when nothing
    /// tells which conversation it acts for.
    pub about: String,
    pub mark: String,
    pub kind: RiskKind,
    /// What the user is told.
    pub say: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiskKind {
    Earlier(OpenState),
    /// Nothing tells which conversation the write acts for.
    NoSource,
    /// Told by the process this one works for.
    Upstream,
}

impl Risk {
    /// One found by the process this one works for.
    pub fn elsewhere(why: &str) -> Risk {
        Risk { about: "upstream".into(), mark: String::new(), kind: RiskKind::Upstream, say: why.to_string() }
    }

    /// Whether the user's plain approval is not enough: they have to say
    /// that they want another one done in spite of it.
    pub fn takes_acceptance(&self) -> bool {
        matches!(self.kind, RiskKind::Earlier(OpenState::Unknown | OpenState::Applied))
    }

    pub fn running(&self) -> bool {
        self.kind == RiskKind::Earlier(OpenState::Running)
    }
}

/// What the user has to know before `write` goes out. `executors` tell where
/// earlier writes went that were attempted before this was recorded; without
/// them such a one counts as unclear.
pub fn risks(db: &Db, executors: Option<&ExecutorRegistry>, write: &Write) -> Result<Vec<Risk>> {
    let q = ApprovalQueue::new(db);
    let mut found = Vec::new();
    if q.source_of(write.origin)?.is_none() {
        found.push(Risk {
            about: write.origin.to_string(),
            mark: "no source".into(),
            kind: RiskKind::NoSource,
            say: "无法确认这次操作由哪个会话发起，也就无法核对是否重复；常设授权不能代替你的确认".into(),
        });
    }
    for open in q.open_writes(write.origin, write.id)? {
        if relates(db, executors, write, &open)? {
            found.push(Risk {
                say: describe(&open),
                about: open.approval.id,
                mark: open.mark,
                kind: RiskKind::Earlier(open.state),
            });
        }
    }
    Ok(found)
}

/// Where an earlier write went; `None` when it did not write.
fn went_to(executors: Option<&ExecutorRegistry>, open: &OpenWrite) -> Option<WritePlace> {
    let earlier = &open.approval;
    if !writes(earlier.class) {
        return None;
    }
    match (&open.went_to, executors) {
        (Some(place), _) => Some(place.clone()),
        (None, Some(executors)) => place_of(executors, &earlier.kind, earlier.class, &earlier.payload),
        (None, None) => {
            Some(WritePlace { place: None, arguments_hash: hash_payload(&business(&earlier.payload)) })
        }
    }
}

/// The approval already waiting for the user that `proposal` would be a
/// second way around: another attempt at the same operation, made through
/// another tool. It is one when
///
/// * the proposal says which operation it attempts again (`corrects`), and
///   an attempt at that waits; or
/// * nothing is said, but an earlier write of the conversation is open, the
///   waiting one makes that request again, and the proposal goes to the same
///   place. Its arguments do not matter: rewording a request is the easiest
///   thing there is, and no comparison tells a reworded one from another.
///
/// The second does not show that the two are one operation, only that this
/// is unclear; so the proposal is held until the user has decided, never
/// merged into the other. Without an open write and a repeat of it waiting,
/// nothing is held here. Neither a tool's name nor its description is
/// looked at.
///
/// The tool that made the waiting one may still propose it otherwise: then
/// the user chooses between contents, not between ways in.
pub(crate) fn awaiting_decision(
    db: &Db,
    executors: &ExecutorRegistry,
    proposal: &NewApproval,
    corrects: Option<&str>,
    now: &Timestamp,
) -> Result<Option<Approval>> {
    let NewApproval { kind, class, payload, origin, .. } = proposal;
    let Some(place) = place_of(executors, kind, *class, payload) else {
        return Ok(None);
    };
    let q = ApprovalQueue::new(db);
    // A target nobody can tell is not known to be the same tool's.
    let same_tool = |a: &Approval| {
        a.kind == *kind
            && executors.get(kind).is_some_and(|exec| {
                let target = exec.correction_target(payload);
                target.is_some() && target == exec.correction_target(&a.payload)
            })
    };
    if let Some(of) = corrects {
        let waiting = q
            .operation_attempts(of)?
            .into_iter()
            .find(|a| a.status_at(now) == ApprovalStatus::Pending && !same_tool(a));
        if waiting.is_some() {
            return Ok(waiting);
        }
    }
    if place.place.is_none() {
        return Ok(None);
    }
    let open: Vec<(String, WritePlace)> = q
        .open_writes(origin, None)?
        .into_iter()
        .filter_map(|open| went_to(Some(executors), &open).map(|at| (open.approval.id, at)))
        .filter(|(_, at)| at.place == place.place)
        .collect();
    if open.is_empty() {
        return Ok(None);
    }
    for a in q.waiting(origin, now)? {
        let Some(at) = place_of(executors, &a.kind, a.class, &a.payload).filter(|at| at.place == place.place) else {
            continue;
        };
        let another = another_tool(Some(executors), (kind, payload), (&a.kind, &a.payload));
        if !(another || (!same_tool(&a) && at == place)) {
            continue;
        }
        // It repeats an open write by its arguments, or because it says so.
        let attempts = q.operation_attempts(&a.id)?;
        let repeats = open.iter().any(|(id, went_to)| *went_to == at || attempts.iter().any(|of| of.id == *id));
        if repeats {
            return Ok(Some(a));
        }
    }
    Ok(None)
}

/// Whether two payloads, each with its kind, are known to come from two
/// different tools. Two of one kind that cannot be told apart may be the same
/// one, which may offer other contents. Without executors, as where a
/// sub-agent's write is admitted, third-party payloads still name their tool.
fn another_tool(executors: Option<&ExecutorRegistry>, a: (&str, &Value), b: (&str, &Value)) -> bool {
    if a.0 != b.0 {
        return true;
    }
    matches!((tool_of(executors, a), tool_of(executors, b)), (Some(a), Some(b)) if a != b)
}

/// Whether both are known to come from one tool. Not the opposite of
/// [`another_tool`]: of two that cannot be told apart, neither is known.
fn same_tool(executors: Option<&ExecutorRegistry>, a: (&str, &Value), b: (&str, &Value)) -> bool {
    a.0 == b.0 && matches!((tool_of(executors, a), tool_of(executors, b)), (Some(a), Some(b)) if a == b)
}

/// The tool a payload, with its kind, names; `None` when it does not tell.
fn tool_of(executors: Option<&ExecutorRegistry>, (kind, payload): (&str, &Value)) -> Option<String> {
    match executors {
        Some(executors) => executors.get(kind)?.tool_subject(payload),
        None => [("server", "tool"), ("connector", "op")]
            .into_iter()
            .find_map(|(of, name)| Some(format!("{}/{}", payload[of].as_str()?, payload[name].as_str()?))),
    }
}

/// Whether what `earlier` was to do, a write that went `to`, has been done
/// after all. Two things show that, and nothing else does:
///
/// * an attempt linked to it succeeded, and the user had agreed to that one
///   as the same operation, or found out themself that it took effect. The
///   link alone is only the model's word;
/// * the very same call succeeded later in the conversation: the same tool,
///   place and arguments.
///
/// Equal arguments through another tool do not: a draft may be saved with the
/// text of the request that is to be submitted, and where a write goes does
/// not tell what is done there.
fn done_after_all(
    db: &Db,
    executors: Option<&ExecutorRegistry>,
    earlier: &Approval,
    to: &WritePlace,
    origin: &str,
) -> Result<bool> {
    let (q, ledger) = (ApprovalQueue::new(db), ActionLedger::new(db));
    let done = |a: &Approval| -> Result<bool> { Ok(ledger.status(&a.idempotency_key)?.as_deref() == Some("done")) };
    for a in q.operation_attempts(&earlier.id)? {
        let agreed = !a.reasons.iter().any(|why| why.starts_with(AUTO_REASON));
        if done(&a)? && (agreed || reconciliation::decision(&db.conn(), &a.id)? == Some(true)) {
            return Ok(true);
        }
    }
    // Without a place, equal arguments may have gone to different ones.
    if to.place.is_none() {
        return Ok(false);
    }
    for a in q.of_conversation(origin, Some(ApprovalStatus::Executed))? {
        if same_tool(executors, (&earlier.kind, &earlier.payload), (&a.kind, &a.payload))
            && q.proposed_after(&a.id, &earlier.id)?
            && done(&a)?
            && wrote_to(&q, executors, &a)?.as_ref() == Some(to)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where `a` writes, or was recorded to have written.
fn wrote_to(q: &ApprovalQueue, executors: Option<&ExecutorRegistry>, a: &Approval) -> Result<Option<WritePlace>> {
    if let Some(place) = q.write_place(&a.id)? {
        return Ok(Some(place));
    }
    Ok(executors.and_then(|executors| place_of(executors, &a.kind, a.class, &a.payload)))
}

/// The earlier write `proposal`, made by a tool that says it does without
/// approval, would be a way around: one of the conversation to the same
/// place, by another tool, that waits or expired, was refused by the user or
/// withdrawn, or did not go through. The model may withdraw a proposal itself,
/// so that opens no way either; one replaced by a newer version is judged by
/// that version. Whether that tool's word is meant that way is not for the
/// model to weigh while it is stuck, and asking the user to approve the way
/// past their own approval is no way out either. Where nothing is in the way,
/// such a tool is treated like any other.
///
/// Only approvals of the proposal's own conversation are ever returned, since
/// the answer tells of them. One it names that is not there, or is another
/// conversation's, is passed over here alike and refused where links are
/// checked.
pub(crate) fn way_around(
    db: &Db,
    executors: &ExecutorRegistry,
    proposal: &NewApproval,
    now: &Timestamp,
) -> Result<Option<Approval>> {
    let NewApproval { kind, class, payload, origin, .. } = proposal;
    let Some(place) = place_of(executors, kind, *class, payload) else {
        return Ok(None);
    };
    let q = ApprovalQueue::new(db);
    let another = |a: &Approval| another_tool(Some(executors), (kind, payload), (&a.kind, &a.payload));
    if let Some(of) = payload.get(crate::verification::PAYLOAD_CORRECTS_KEY).and_then(Value::as_str) {
        let ours = |a: &Approval| ids::same_conversation(&a.origin, origin);
        let named = match q.get(of.trim()) {
            Ok(named) => Some(named).filter(ours),
            Err(Error::NotFound(_)) => None,
            Err(error) => return Err(error),
        };
        if let Some(named) = named {
            let found = q.operation_attempts(&named.id)?.into_iter().find(|a| ours(a) && another(a));
            if found.is_some() {
                return Ok(found);
            }
        }
    }
    let ledger = ActionLedger::new(db);
    for a in q.of_conversation(origin, None)?.into_iter().rev() {
        let stuck = match a.status_at(now) {
            ApprovalStatus::Pending
            | ApprovalStatus::Approved
            | ApprovalStatus::Rejected
            | ApprovalStatus::Expired
            | ApprovalStatus::Failed
            | ApprovalStatus::NeedsReview => true,
            ApprovalStatus::Invalidated => a.superseded_by().is_none(),
            ApprovalStatus::Executed => {
                ledger.status(&a.idempotency_key)?.as_deref() == Some(hatch_policy::ledger::REPORTED_ERROR)
            }
        };
        if !stuck || !writes(a.class) || !another(&a) {
            continue;
        }
        let Some(at) = wrote_to(&q, Some(executors), &a)? else {
            continue;
        };
        if same_place(&at, (&a.kind, a.class), &place, (kind, *class))
            && !done_after_all(db, Some(executors), &a, &at, origin)?
        {
            return Ok(Some(a));
        }
    }
    Ok(None)
}

/// Whether two writes go to one place. Where one cannot tell, one of the same
/// kind or class may.
fn same_place(a: &WritePlace, of_a: (&str, ActionClass), b: &WritePlace, of_b: (&str, ActionClass)) -> bool {
    match (&a.place, &b.place) {
        (Some(a), Some(b)) => a == b,
        _ => of_a.0 == of_b.0 || of_a.1 == of_b.1,
    }
}

fn relates(
    db: &Db,
    executors: Option<&ExecutorRegistry>,
    write: &Write,
    open: &OpenWrite,
) -> Result<bool> {
    let earlier = &open.approval;
    let Some(went_to) = went_to(executors, open) else {
        return Ok(false);
    };
    if !same_place(&went_to, (&earlier.kind, earlier.class), write.place, (write.kind, write.class)) {
        return Ok(false);
    }
    // Arguments that cannot be compared are not known to differ: of two
    // writes one of which does not tell its place, only those of one kind
    // state them alike.
    let comparable = went_to.place.is_some() == write.place.place.is_some()
        && (went_to.place.is_some() || earlier.kind == write.kind);
    let same_arguments = !comparable || went_to.arguments_hash == write.place.arguments_hash;
    Ok(match open.state {
        OpenState::Running | OpenState::Unknown => true,
        OpenState::Applied => same_arguments,
        // Changing the request is what an error asks for. Changing the tool
        // is not: that may be a way around what refused it, however the
        // request is worded, and no standing grant was given for that. It
        // stays so until the request is done, or the user settles how the
        // earlier attempt ended.
        OpenState::ReportedError => {
            same_arguments
                || (another_tool(executors, (write.kind, write.payload), (&earlier.kind, &earlier.payload))
                    && !done_after_all(db, executors, earlier, &went_to, write.origin)?)
        }
    })
}

/// One line on an earlier write, for the reasons of a proposal.
fn describe(open: &OpenWrite) -> String {
    let a = &open.approval;
    let state = match open.state {
        OpenState::Running => "正在执行，或执行时中断，结束前不能再写同一处",
        OpenState::Unknown => "结果未知，可能已经生效",
        OpenState::ReportedError => "执行报错，可能已部分生效",
        OpenState::Applied => "已核对为生效，再做就是另外一笔",
    };
    let request: String = a.preview.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = request.chars().take(300).collect();
    let more = if clipped.len() < request.len() { "…" } else { "" };
    format!(
        "审批 {}（{}，状态 {}）写的是同一处，{state}。原请求：{clipped}{more}",
        a.id,
        a.title,
        a.status.as_str()
    )
}

/// The rows [`ApprovalQueue::show_risks`] keeps.
fn rows(risks: &[Risk]) -> Vec<(String, String, String)> {
    risks.iter().map(|r| (r.about.clone(), r.mark.clone(), r.say.clone())).collect()
}

/// Show pending approval `id` with `risks`, in place of any it had.
pub fn show(q: &ApprovalQueue, id: &str, risks: &[Risk], now: &Timestamp) -> Result<()> {
    q.show_risks(id, &rows(risks), now)
}

/// How `a` stands now.
struct Standing {
    /// Where it writes; `None` when it does not.
    place: Option<WritePlace>,
    risks: Vec<Risk>,
    basis: Option<String>,
    /// What the user was last shown.
    shown: Vec<ShownRisk>,
    bound: Option<String>,
}

impl Standing {
    fn of(db: &Db, executors: &ExecutorRegistry, a: &Approval) -> Result<Standing> {
        let q = ApprovalQueue::new(db);
        let (mut found, mut basis) = (Vec::new(), None);
        let place = place_of(executors, &a.kind, a.class, &a.payload);
        if let Some(place) = &place {
            let write = Write { kind: &a.kind, class: a.class, origin: &a.origin, id: Some(&a.id), place, payload: &a.payload };
            found = risks(db, Some(executors), &write)?;
            basis = basis_of(db, executors, &write, &a.payload)?;
        }
        Ok(Standing { place, risks: found, basis, shown: q.shown_risks(&a.id)?, bound: q.basis(&a.id)? })
    }

    fn as_shown(&self, risk: &Risk) -> Option<&ShownRisk> {
        self.shown.iter().find(|s| s.about == risk.about && s.mark == risk.mark)
    }

    /// Why what the user was last shown is not how things stand now. With
    /// nothing left to warn of, an agreement given in spite of more still
    /// holds; with anything left, they have to see exactly that.
    fn outdated(&self) -> Option<&'static str> {
        if self.bound.is_some() && self.bound != self.basis {
            return Some("发起会话、写入目标、账号或执行配置在展示之后有变化");
        }
        let as_shown = self.risks.is_empty()
            || (self.risks.len() == self.shown.len() && self.risks.iter().all(|r| self.as_shown(r).is_some()));
        (!as_shown).then_some("与它相关的写入在展示之后有变化")
    }

    /// Show pending approval `id` as things stand now.
    fn show(&self, q: &ApprovalQueue, id: &str, now: &Timestamp) -> Result<()> {
        if let Some(basis) = &self.basis {
            q.bind_basis(id, basis, now)?;
        }
        show(q, id, &self.risks, now)
    }
}

/// Admit approved `a`, never attempted: record where it goes, or, when the
/// user did not agree to it as things stand now, put it before them again
/// with what they need to know, and say so. Call it in the transaction that
/// records the attempt.
pub(crate) fn admit(
    db: &Db,
    executors: &ExecutorRegistry,
    a: &Approval,
    now: &Timestamp,
) -> Result<std::result::Result<Option<WritePlace>, String>> {
    let q = ApprovalQueue::new(db);
    let standing = Standing::of(db, executors, a)?;
    let agreed = |risk: &Risk| {
        !risk.running() && standing.as_shown(risk).is_some_and(|s| s.accepted || !risk.takes_acceptance())
    };
    let against = match standing.risks.iter().find(|risk| !agreed(risk)) {
        Some(open) => Some(open.say.as_str()),
        None => standing.outdated(),
    };
    if let Some(against) = against {
        let why = format!("需要你重新确认：{against}");
        if q.reopen(&a.id, &why)? {
            standing.show(&q, &a.id, now)?;
        }
        return Ok(Err(why));
    }
    if let Some(place) = &standing.place {
        q.record_write_place(&a.id, place, now)?;
    }
    Ok(Ok(standing.place))
}

/// Put approved `id` before the user again, shown with `risks`. At once, so
/// nobody decides on it in between without having seen them.
pub fn send_back(db: &Db, id: &str, risks: &[Risk], why: &str, now: &Timestamp) -> Result<()> {
    db.transaction(|_| {
        let q = ApprovalQueue::new(db);
        if q.reopen(id, why)? {
            show(&q, id, risks, now)?;
        }
        Ok(())
    })
}

/// What stands against the user's approval of pending `id` as they give it:
/// `None` when nothing does, and then the approval is bound to things as they
/// are. `independent` is their explicit word that they know it may repeat an
/// earlier write and want another one done.
///
/// What they were shown may be out of date; then it is renewed and they are
/// asked to look again, since they cannot have agreed to it. Of one decided
/// in the meantime nothing is renewed: that decision stands as it was made.
pub fn objection(
    db: &Db,
    executors: &ExecutorRegistry,
    id: &str,
    independent: bool,
    now: &Timestamp,
) -> Result<Option<String>> {
    db.transaction(|_| {
        let q = ApprovalQueue::new(db);
        let current = q.get(id)?;
        if current.status != ApprovalStatus::Pending {
            return Ok(Some(format!("审批 {id} 状态为 {}，这次决定没有生效", current.status.as_str())));
        }
        let standing = Standing::of(db, executors, &current)?;
        if let Some(changed) = standing.outdated() {
            standing.show(&q, id, now)?;
            return Ok(Some(format!(
                "审批 {id} 没有执行：{changed}，提示已更新，审批保持待决。请用 `hatch approvals show {id}` 看过后再决定"
            )));
        }
        if let Some(risk) = standing.risks.iter().find(|r| r.running()) {
            return Ok(Some(format!(
                "审批 {id} 没有执行：{}。审批保持待决，请等它结束后再决定；若执行它的进程已退出，先用 `hatch approvals settle {} --interrupted` 标为结果未知",
                risk.say, risk.about
            )));
        }
        if let Some(risk) = standing.risks.iter().find(|r| r.takes_acceptance()).filter(|_| !independent) {
            let first = if risk.kind == RiskKind::Earlier(OpenState::Unknown) {
                format!("普通批准不能说明它没有生效。请先核对，再用 `hatch approvals settle {}` 说明结果；", risk.about)
            } else {
                String::new()
            };
            return Ok(Some(format!(
                "审批 {id} 没有执行：{}。{first}确实要另做一笔时，用 `hatch approvals approve {id} --independent`，表示知晓可能重复。审批保持待决",
                risk.say
            )));
        }
        if let Some(basis) = &standing.basis {
            q.bind_basis(id, basis, now)?;
        }
        Ok(None)
    })
}
