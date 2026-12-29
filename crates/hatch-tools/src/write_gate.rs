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
//! | reported an error | asks the user, for the same arguments |
//!
//! Where a place cannot be told, writes of the same kind or class count as
//! going there. Reads, other places and other conversations are not held.
//!
//! The question is asked when a write is proposed, and again in the
//! transaction that admits an attempt, against what the user was shown.

use crate::dispatch_facts::writes;
use crate::executors::ExecutorRegistry;
use hatch_core::time::Timestamp;
use hatch_core::{ids, Result};
use hatch_policy::approvals::hash_payload;
use hatch_policy::{ActionClass, Approval, ApprovalQueue, ApprovalStatus, NewApproval, OpenState, OpenWrite, ShownRisk, WritePlace};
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
fn business(payload: &Value) -> Value {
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
        let write = Write { kind, class: *class, origin, id: None, place: &place };
        Ok(Outlook {
            risks: risks(db, Some(executors), &write)?,
            basis: basis_of(db, executors, &write, payload)?,
        })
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
        if relates(executors, write, &open) {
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

fn relates(executors: Option<&ExecutorRegistry>, write: &Write, open: &OpenWrite) -> bool {
    let earlier = &open.approval;
    if !writes(earlier.class) {
        return false;
    }
    let went_to = match (&open.went_to, executors) {
        (Some(place), _) => place.clone(),
        (None, Some(executors)) => {
            match place_of(executors, &earlier.kind, earlier.class, &earlier.payload) {
                Some(place) => place,
                None => return false,
            }
        }
        (None, None) => WritePlace { place: None, arguments_hash: hash_payload(&business(&earlier.payload)) },
    };
    let same_place = match (&went_to.place, &write.place.place) {
        (Some(a), Some(b)) => a == b,
        _ => earlier.kind == write.kind || earlier.class == write.class,
    };
    // Arguments that cannot be compared are not known to differ: of two
    // writes one of which does not tell its place, only those of one kind
    // state them alike.
    let comparable = went_to.place.is_some() == write.place.place.is_some()
        && (went_to.place.is_some() || earlier.kind == write.kind);
    let same_arguments = !comparable || went_to.arguments_hash == write.place.arguments_hash;
    same_place
        && match open.state {
            OpenState::Running | OpenState::Unknown => true,
            OpenState::ReportedError | OpenState::Applied => same_arguments,
        }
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
            let write = Write { kind: &a.kind, class: a.class, origin: &a.origin, id: Some(&a.id), place };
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
