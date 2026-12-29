//! Shared fixtures for the P0 approval-unification drills
//! (`approval_service_drill`): an in-memory database + temp-home
//! app, approval/task factories, and the test-double executors. No
//! real account, nothing leaves the machine.

#![cfg(test)]

use crate::app::App;
use chrono::Duration as ChronoDuration;
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_policy::{ActionClass, ApprovalQueue, NewApproval, SubmitOutcome};
use hatch_store::{params, Db};
use hatch_tasks::{TaskApprovals, TaskStore};
use hatch_tools::{ActionExecutor, ExecContext};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

pub(crate) fn setup() -> (Arc<Db>, Arc<App>, TempDir, Timestamp) {
    let db = Arc::new(Db::open_in_memory().unwrap());
    let home = TempDir::new().unwrap();
    let app = Arc::new(App::open_with_db(Some(home.path()), Arc::clone(&db)).unwrap());
    let now = parse_rfc3339("2026-11-03T09:00:00+08:00").unwrap();
    (db, app, home, now)
}

/// A `send_email` approval with a test payload. The recipient is a
/// reserved `.invalid` address, so even a stub that leaked would
/// have nowhere to send to.
pub(crate) fn email_approval(db: &Db, key: &str, now: &Timestamp) -> String {
    let payload = json!({"to": ["test@example.invalid"], "subject": "drill", "body": "drill"});
    approval(db, key, "send_email", payload, now)
}

pub(crate) fn approval(db: &Db, key: &str, kind: &str, payload: Value, now: &Timestamp) -> String {
    let q = ApprovalQueue::new(db);
    match q
        .submit(
            &NewApproval {
                turn_id: String::new(),
                idempotency_key: key.into(),
                kind: kind.into(),
                class: ActionClass::SendMessage,
                title: "drill".into(),
                preview: "drill".into(),
                payload,
                reasons: vec![],
                origin: "drill".into(),
                ttl: ChronoDuration::hours(72),
            },
            now,
        )
        .unwrap()
    {
        SubmitOutcome::Created(id) => id,
        SubmitOutcome::Existing(id, _) => panic!("approval key {key} already used ({id})"),
    }
}

pub(crate) fn make_task(db: &Db, kind: &str, source: &str, now: &Timestamp) -> String {
    let store = TaskStore::new(db);
    let task = store
        .create(kind, "drill task", "drill", "", 3, None, now)
        .unwrap();
    store.set_source(&task.id, source, now).unwrap();
    task.id
}

pub(crate) fn link(db: &Db, task_id: &str, approval_id: &str, now: &Timestamp) {
    let version = TaskStore::new(db)
        .get(task_id)
        .unwrap()
        .unwrap()
        .plan_version;
    TaskApprovals::new(db)
        .link(task_id, approval_id, version, "step-1", now)
        .unwrap();
}

pub(crate) fn ledger_status(db: &Db, key: &str) -> String {
    db.conn()
        .query_row(
            "SELECT status FROM action_ledger WHERE idempotency_key = ?1",
            params![key],
            |r| r.get(0),
        )
        .unwrap()
}

/// How many mails landed in the outbox fixture runs send to. One `.eml`
/// per send; `outbox.jsonl` is the index, not a mail.
pub(crate) fn outbox_files(app: &App) -> usize {
    std::fs::read_dir(app.home.join("outbox").join("fixtures"))
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "eml"))
        .count()
}

/// The kind [`stub`] carries out. What it does is no part of the drills.
pub(super) const DRILL_KIND: &str = "drill_action";

/// An action that reaches outside, for [`stub`] to carry out.
pub(crate) fn outside_action(db: &Db, key: &str, now: &Timestamp) -> String {
    approval(db, key, DRILL_KIND, json!({"target": "drill"}), now)
}

struct Stub<F> {
    ran: Arc<AtomicUsize>,
    then: F,
}

impl<F: Fn() -> Result<String> + Send + Sync> ActionExecutor for Stub<F> {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["drill"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        DRILL_KIND
    }

    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        self.ran.fetch_add(1, Ordering::SeqCst);
        (self.then)()
    }
}

/// Counts the times it ran and ends each as `then` says.
pub(crate) fn stub(
    ran: &Arc<AtomicUsize>,
    then: impl Fn() -> Result<String> + Send + Sync + 'static,
) -> Arc<dyn ActionExecutor> {
    Arc::new(Stub { ran: Arc::clone(ran), then })
}

pub(crate) fn succeeds() -> Result<String> {
    Ok("stub:done".into())
}

/// A definite failure: the other side said no.
pub(crate) fn is_refused() -> Result<String> {
    Err(Error::not_attempted("supplier refused: 550 rejected"))
}

/// It may already have happened: the receipt was lost.
pub(crate) fn loses_the_receipt() -> Result<String> {
    Err(Error::UnknownOutcome("receipt lost after submit".into()))
}
