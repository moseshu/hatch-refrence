//! T09a: writes of a sub-agent's process, admitted by the process it works
//! for.
//!
//! The child has a database of its own and cannot see what else its
//! conversation left open, nor would anyone learn of a write it was carrying
//! out when it died. So right before each write it asks here ([`Relay::admit`])
//! and tells how it ended ([`Relay::ended`]). The write is recorded in this
//! database, in the transaction that checks it, before the child sends
//! anything. A child that has a parent process itself asks on, so the
//! database at the top knows of every write whatever the nesting.

use super::process::ApprovalWire;
use hatch_core::time::{now, parse_rfc3339, to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_policy::ledger::REPORTED_ERROR;
use hatch_policy::{
    ActionClass, ActionLedger, Approval, ApprovalQueue, ApprovalStatus, LedgerState, NewApproval,
    SubmitOutcome, WritePlace,
};
use hatch_store::{lineage, params, Db, DbResultExt};
use hatch_tools::write_gate::{self, Risk, Write};
use hatch_tools::Upstream;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// How long a child waits to be told whether it may write. Not told in time,
/// it does not write.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

const AUTO_NOTE: &str = "子代理按授权自动执行";

/// `a` as it stands in `db`, for the process above; `place` is where it
/// writes, if it does.
pub(crate) fn wire(db: &Db, a: &Approval, place: Option<WritePlace>) -> ApprovalWire {
    let ledger = ActionLedger::new(db);
    ApprovalWire {
        idempotency_key: a.idempotency_key.clone(),
        kind: a.kind.clone(),
        class: a.class.as_str().to_string(),
        title: a.title.clone(),
        preview: a.preview.clone(),
        payload: a.payload.clone(),
        reasons: a.reasons.clone(),
        origin: a.origin.clone(),
        created_at: to_rfc3339(&a.created_at),
        expires_at: to_rfc3339(&a.expires_at),
        status: a.status.as_str().to_string(),
        result: ledger.result(&a.idempotency_key).ok().flatten().unwrap_or_default(),
        ledger: ledger.status(&a.idempotency_key).ok().flatten().unwrap_or_default(),
        note: a.note.clone(),
        place,
    }
}

// ------------------------------------------------------------ the child

/// The parent's answers, by idempotency key: why a write may not be made, or
/// `None` when it may.
#[derive(Clone, Default)]
pub(crate) struct Answers(Arc<(Mutex<HashMap<String, Option<String>>>, Condvar)>);

impl Answers {
    pub(crate) fn put(&self, key: String, refused: Option<String>) {
        self.0 .0.lock().unwrap_or_else(|p| p.into_inner()).insert(key, refused);
        self.0 .1.notify_all();
    }

    fn forget(&self, key: &str) {
        self.0 .0.lock().unwrap_or_else(|p| p.into_inner()).remove(key);
    }

    fn wait(&self, key: &str, limit: Duration) -> Option<Option<String>> {
        let answers = self.0 .0.lock().unwrap_or_else(|p| p.into_inner());
        let (mut answers, _) = self
            .0
             .1
            .wait_timeout_while(answers, limit, |answers| !answers.contains_key(key))
            .unwrap_or_else(|p| p.into_inner());
        answers.remove(key)
    }
}

/// The parent process, as a child asks it.
pub(crate) struct ParentLedger<F> {
    /// Writes one event to the parent.
    pub(crate) tell: F,
    pub(crate) answers: Answers,
}

impl<F: Fn(&super::ChildEvent) + Send + Sync> Upstream for ParentLedger<F> {
    fn admit(&self, db: &Db, a: &Approval, place: &WritePlace) -> Result<std::result::Result<(), String>> {
        self.answers.forget(&a.idempotency_key);
        (self.tell)(&super::ChildEvent::Admit { approval: wire(db, a, Some(place.clone())) });
        Ok(match self.answers.wait(&a.idempotency_key, ANSWER_TIMEOUT) {
            Some(None) => Ok(()),
            Some(Some(why)) => Err(why),
            None => Err("主进程没有及时答复，未发出".into()),
        })
    }

    fn ended(&self, db: &Db, a: &Approval) {
        (self.tell)(&super::ChildEvent::Ended { approval: wire(db, a, None) });
    }
}

// ----------------------------------------------------------- the parent

/// Admits the writes of the child running as `run_id` into `db`, and with
/// the process this one works for, if any.
pub(crate) struct Relay<'a> {
    pub(crate) db: &'a Db,
    pub(crate) run_id: &'a str,
    pub(crate) upstream: Option<Arc<dyn Upstream>>,
}

impl Relay<'_> {
    /// Record the write the child is about to make; or why it may not make
    /// it, and then nothing is left open here.
    pub(crate) fn admit(&self, w: &ApprovalWire) -> Option<String> {
        match self.try_admit(w, &now()) {
            Ok(Ok(())) => None,
            Ok(Err(why)) => Some(why),
            Err(e) => Some(format!("无法登记这次执行（{e}）")),
        }
    }

    fn try_admit(&self, w: &ApprovalWire, now: &Timestamp) -> Result<std::result::Result<(), String>> {
        let Some(place) = &w.place else {
            return Ok(Err("没有说明要写到哪里".into()));
        };
        let q = ApprovalQueue::new(self.db);
        let ledger = ActionLedger::new(self.db);
        let admitted = self.db.transaction(|c| {
            note_source(c, w, self.run_id, now)?;
            let class = ActionClass::parse(&w.class)?;
            let key = key_for(&q, w, true)?;
            if q.by_key(&key)?.is_some() {
                return Ok(Err("本次委派中已经登记过这个动作".to_string()));
            }
            let write = Write { kind: &w.kind, class, origin: &w.origin, id: None, place, payload: &w.payload };
            if let Some(risk) = write_gate::risks(self.db, None, &write)?.into_iter().next() {
                return Ok(Err(risk.say));
            }
            let id = q.submit(&proposal(w, class, key.clone()), now)?.id().to_string();
            let decided = q.decide(&id, true, AUTO_NOTE, now)?;
            if decided != ApprovalStatus::Approved || ledger.begin(&key, &w.kind, now)? != LedgerState::Fresh {
                return Err(Error::Conflict(format!("审批 {id} 不能开始执行")));
            }
            q.record_write_place(&id, place, now)?;
            Ok(Ok(id))
        })?;
        let id = match admitted {
            Ok(id) => id,
            Err(why) => return Ok(Err(why)),
        };
        let Some(upstream) = &self.upstream else {
            return Ok(Ok(()));
        };
        let a = q.get(&id)?;
        let refused = match upstream.admit(self.db, &a, place) {
            Ok(Ok(())) => return Ok(Ok(())),
            Ok(Err(why)) => why,
            Err(e) => format!("无法登记这次执行（{e}）"),
        };
        ledger.fail(&a.idempotency_key, &refused, now)?;
        write_gate::send_back(self.db, &id, &[Risk::elsewhere(&refused)], &refused, now)?;
        upstream.ended(self.db, &q.get(&id)?);
        Ok(Err(refused))
    }

    /// The child tells how a write ended.
    pub(crate) fn ended(&self, w: &ApprovalWire) {
        if let Err(e) = self.try_end(w, &now()) {
            // Its attempt stays open here, so it is reported as unknown when
            // the child ends.
            let _ = self.db.audit("subagent", "write_end_not_recorded", &format!("{}: {e}", w.idempotency_key));
        }
    }

    fn try_end(&self, w: &ApprovalWire, now: &Timestamp) -> Result<()> {
        let q = ApprovalQueue::new(self.db);
        let Some(a) = q.by_key(&key_for(&q, w, true)?)?.filter(|a| a.origin == w.origin) else {
            return Ok(());
        };
        self.db.transaction(|_| record_end(self.db, &a, w, now))?;
        if let Some(upstream) = &self.upstream {
            upstream.ended(self.db, &q.get(&a.id)?);
        }
        Ok(())
    }
}

/// The work of `w` was delegated by the run it was reported through.
fn note_source(c: &hatch_store::rusqlite::Connection, w: &ApprovalWire, run_id: &str, now: &Timestamp) -> Result<()> {
    let run = format!("subagent:{run_id}");
    if w.origin == run {
        return Ok(());
    }
    lineage::record(c, &w.origin, &run, now)
}

/// The key of `w` in this database. The child could not see what its key
/// belongs to here: one of another origin is another action, except that a
/// proposal not carried out joins the one its conversation already has
/// waiting.
fn key_for(q: &ApprovalQueue, w: &ApprovalWire, attempted: bool) -> Result<String> {
    let Some(existing) = q.by_key(&w.idempotency_key)? else {
        return Ok(w.idempotency_key.clone());
    };
    if existing.origin == w.origin {
        return Ok(w.idempotency_key.clone());
    }
    if !attempted && existing.status == ApprovalStatus::Pending {
        let source = q.source_of(&w.origin)?;
        if source.is_some() && q.source_of(&existing.origin)? == source {
            return Ok(w.idempotency_key.clone());
        }
    }
    Ok(format!("{}#origin:{}", w.idempotency_key, w.origin))
}

fn proposal(w: &ApprovalWire, class: ActionClass, idempotency_key: String) -> NewApproval {
    let ttl = match (parse_rfc3339(&w.created_at), parse_rfc3339(&w.expires_at)) {
        (Ok(created), Ok(expires)) => expires - created,
        _ => chrono::Duration::hours(24),
    };
    NewApproval {
        turn_id: String::new(),
        idempotency_key,
        kind: w.kind.clone(),
        class,
        title: w.title.clone(),
        preview: w.preview.clone(),
        payload: w.payload.clone(),
        reasons: w.reasons.clone(),
        origin: w.origin.clone(),
        ttl,
    }
}

/// Settle the attempt open for `a` as the child reports it; what it does not
/// clearly say ended is unknown. An attempt already settled stays as it is.
fn record_end(db: &Db, a: &Approval, w: &ApprovalWire, now: &Timestamp) -> Result<()> {
    let q = ApprovalQueue::new(db);
    let ledger = ActionLedger::new(db);
    let key = a.idempotency_key.as_str();
    if a.status != ApprovalStatus::Approved || ledger.status(key)?.as_deref() != Some("in_progress") {
        return Ok(());
    }
    let result = if w.result.is_empty() { "子代理已执行（结果见子代理过程摘录）" } else { w.result.as_str() };
    match (w.ledger.as_str(), w.status.as_str()) {
        // An older child tells only the status.
        ("done", _) | ("", "executed") => {
            // The ledger result is the receipt: completion verification
            // locates the effect by it.
            ledger.complete(key, &w.result, now)?;
            q.mark_executed(&a.id, result, now)
        }
        (REPORTED_ERROR, "failed") => {
            ledger.reported_error(key, &w.result, now)?;
            q.mark_failed(&a.id, result, now)
        }
        (REPORTED_ERROR, _) => {
            ledger.reported_error(key, &w.result, now)?;
            q.mark_executed(&a.id, result, now)
        }
        // Nothing was sent: it is for the user again, or over.
        ("failed", "pending") => {
            ledger.fail(key, &w.result, now)?;
            q.reopen(&a.id, &w.result).map(drop)
        }
        ("failed", _) => {
            ledger.fail(key, &w.result, now)?;
            q.mark_failed(&a.id, &w.note, now)
        }
        _ => {
            let note = if w.note.is_empty() || w.note == AUTO_NOTE { "子代理没有报告结果" } else { w.note.as_str() };
            q.mark_needs_review(&a.id, note, now)
        }
    }
}

/// Whether the child attempted `w`, successfully or not.
fn attempted(w: &ApprovalWire) -> bool {
    matches!(w.status.as_str(), "executed" | "needs_review") || !matches!(w.ledger.as_str(), "" | "failed")
}

/// Bring the approvals of the child that ran as `run_id` into the shared
/// queue, each as far as it came: what was attempted is never proposed anew.
/// Returns their ids here.
pub(crate) fn replay(db: &Db, run_id: &str, wires: &[ApprovalWire], now: &Timestamp) -> Vec<String> {
    let mut brought = Vec::new();
    for w in wires {
        match replay_one(db, run_id, w, now) {
            Ok(id) => brought.push(id),
            Err(e) => {
                let _ = db.audit("subagent", "approval_replay_failed", &format!("{}: {e}", w.idempotency_key));
            }
        }
    }
    brought
}

fn replay_one(db: &Db, run_id: &str, w: &ApprovalWire, now: &Timestamp) -> Result<String> {
    let class = ActionClass::parse(&w.class).map_err(|_| Error::Invalid(format!("未知动作类别 {}", w.class)))?;
    db.transaction(|c| {
        note_source(c, w, run_id, now)?;
        let q = ApprovalQueue::new(db);
        let ran = attempted(w);
        let key = key_for(&q, w, ran)?;
        let out = q.submit(&proposal(w, class, key.clone()), now)?;
        let id = out.id().to_string();
        if ran {
            if q.get(&id)?.status == ApprovalStatus::Pending {
                q.decide(&id, true, AUTO_NOTE, now)?;
                if let Some(place) = &w.place {
                    q.record_write_place(&id, place, now)?;
                }
                ActionLedger::new(db).begin(&key, &w.kind, now)?;
            }
            record_end(db, &q.get(&id)?, w, now)?;
        } else if let (Some(place), SubmitOutcome::Created(_) | SubmitOutcome::Existing(_, ApprovalStatus::Pending)) =
            (&w.place, &out)
        {
            // The user is told what stands against it as seen from here.
            let write = Write { kind: &w.kind, class, origin: &w.origin, id: Some(&id), place, payload: &w.payload };
            write_gate::show(&q, &id, &write_gate::risks(db, None, &write)?, now)?;
        }
        Ok(id)
    })
}

/// The process of `run_id` is gone. What it, or a run below it, was still
/// carrying out may or may not have taken effect.
pub(crate) fn settle_left(db: &Db, run_id: &str, now: &Timestamp) -> Result<usize> {
    let run = format!("subagent:{run_id}");
    let left: Vec<String> = {
        let conn = db.conn();
        let mut st = conn
            .prepare(
                "SELECT a.id FROM approvals a JOIN action_ledger l ON l.idempotency_key = a.idempotency_key \
                 WHERE a.status = 'approved' AND l.status = 'in_progress' \
                   AND (a.origin = ?1 OR a.origin IN (SELECT origin FROM origin_sources WHERE source = ?1))",
            )
            .db()?;
        let rows = st.query_map(params![run], |r| r.get(0)).db()?;
        rows.collect::<hatch_store::rusqlite::Result<_>>().db()?
    };
    let q = ApprovalQueue::new(db);
    for id in &left {
        q.mark_needs_review(id, "子代理进程在执行中结束，没有报告结果，可能已经生效", now)?;
    }
    Ok(left.len())
}

#[cfg(test)]
#[path = "../../tests/unit/subagent/admission.rs"]
mod tests;
