//! What an approval goes through before and after its executor runs.

use hatch_connectors::CalendarRepo;
use hatch_core::{Error, Result};
use hatch_office::{CreateEventExecutor, EmailPayload, EventPayload, SendEmailExecutor};
use hatch_store::Db;
use hatch_tools::{
    execute_approved, ActionExecutor, CurrentVersion, ExecContext, ExecOutcome, ExecutorRegistry,
    PAYLOAD_VERSION_KEY,
};
use hatch_connectors::mail::fixture::FileOutbox;
use hatch_policy::{ActionClass, ActionLedger, ApprovalQueue, ApprovalStatus, NewApproval};
use serde_json::{json, Value};
use std::sync::Arc;

fn setup() -> (Db, tempfile::TempDir, Arc<FileOutbox>, ExecutorRegistry) {
    let db = Db::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ob = Arc::new(FileOutbox::new(dir.path(), "me@126.com").unwrap());
    let reg = ExecutorRegistry::new()
        .with(Arc::new(SendEmailExecutor::new(ob.clone(), "me@126.com")))
        .with(Arc::new(CreateEventExecutor));
    (db, dir, ob, reg)
}

fn approval(key: &str) -> NewApproval {
    let p = EmailPayload {
        to: vec!["a@b.com".into()],
        subject: "Re: x".into(),
        body: "好的".into(),
        in_reply_to: None,
        references: vec![],
    };
    NewApproval {
        turn_id: String::new(),
        idempotency_key: key.into(),
        kind: "send_email".into(),
        class: ActionClass::SendMessage,
        title: "reply".into(),
        preview: p.preview(),
        payload: serde_json::to_value(&p).unwrap(),
        reasons: vec![],
        origin: "test".into(),
        ttl: chrono::Duration::hours(1),
    }
}

#[test]
fn executes_once_only() {
    let (db, _d, ob, reg) = setup();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let id = q.submit(&approval("k"), &now).unwrap().id().to_string();
    assert!(
        execute_approved(&db, &reg, &id, &now).is_err(),
        "pending cannot execute"
    );
    q.decide(&id, true, "", &now).unwrap();
    assert!(matches!(
        execute_approved(&db, &reg, &id, &now).unwrap(),
        ExecOutcome::Executed(_)
    ));
    assert_eq!(ob.entries().unwrap().len(), 1);
    assert!(
        execute_approved(&db, &reg, &id, &now).is_err(),
        "executed cannot execute again"
    );
    assert_eq!(ob.entries().unwrap().len(), 1);
}

#[test]
fn crash_mid_flight_is_not_retried() {
    let (db, _d, ob, reg) = setup();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let id = q.submit(&approval("k2"), &now).unwrap().id().to_string();
    q.decide(&id, true, "", &now).unwrap();
    // Simulate a crash after the ledger entry was opened.
    ActionLedger::new(&db)
        .begin("k2", "send_email", &now)
        .unwrap();
    assert!(matches!(
        execute_approved(&db, &reg, &id, &now).unwrap(),
        ExecOutcome::Ambiguous(_)
    ));
    assert_eq!(ob.entries().unwrap().len(), 0);
    // Unknown outcome is reconciliation, not a definite failure.
    assert_eq!(q.get(&id).unwrap().status, ApprovalStatus::NeedsReview);
}

#[test]
fn tampered_payload_is_refused() {
    let (db, _d, ob, reg) = setup();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let id = q.submit(&approval("k3"), &now).unwrap().id().to_string();
    q.decide(&id, true, "", &now).unwrap();
    db.conn()
        .execute(
            "UPDATE approvals SET payload = ?1 WHERE id = ?2",
            hatch_store::params![
                json!({"to": ["x@evil.example"], "subject": "s", "body": "b"}).to_string(),
                id
            ],
        )
        .unwrap();
    assert!(matches!(
        execute_approved(&db, &reg, &id, &now).unwrap(),
        ExecOutcome::Failed(_)
    ));
    assert_eq!(ob.entries().unwrap().len(), 0);
}

#[test]
fn create_event_executor() {
    let (db, _d, _ob, reg) = setup();
    let now = hatch_core::time::now();
    let p = EventPayload {
        uid: "e1".into(),
        title: "评审".into(),
        starts_at: now,
        ends_at: now + chrono::Duration::hours(1),
        location: String::new(),
        attendees: vec![],
        calendar: "local".into(),
    };
    let r = reg
        .get("create_event")
        .unwrap()
        .execute(
            &serde_json::to_value(&p).unwrap(),
            &ExecContext {
                db: &db,
                now,
                approval_id: "t",
                origin: "test",
                cancel: None,
            },
        )
        .unwrap();
    assert!(r.contains("e1"));
    assert_eq!(
        CalendarRepo::new(&db)
            .between(&now, &(now + chrono::Duration::hours(2)))
            .unwrap()
            .len(),
        1
    );
    assert!(p.preview(&chrono_tz::Asia::Shanghai).contains("(未指定)"));
    assert!(!p.preview(&chrono_tz::Asia::Shanghai).contains("Google"));
}

/// An executor whose definition version a test sets, counting runs.
struct Versioned {
    current: std::sync::Mutex<CurrentVersion>,
    runs: std::sync::atomic::AtomicUsize,
}

impl ActionExecutor for Versioned {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["versioned"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "versioned"
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok("ran".into())
    }
    fn current_version(&self, _payload: &Value, _ctx: &ExecContext) -> CurrentVersion {
        self.current.lock().unwrap().clone()
    }
}

fn current(digest: &str) -> CurrentVersion {
    CurrentVersion::Current { subject: "tool:x".into(), digest: digest.into() }
}

#[test]
fn approvals_run_only_on_the_version_they_were_granted_for() {
    let exec = Arc::new(Versioned {
        current: std::sync::Mutex::new(current("v1")),
        runs: Default::default(),
    });
    let reg = ExecutorRegistry::new().with(exec.clone());
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let grants = hatch_policy::GrantStore::new(&db);
    let grant = grants
        .add(
            &hatch_policy::NewGrant {
                class: hatch_policy::ActionClass::FetchWeb,
                recipients: vec!["*".into()],
                max_uses: None,
                allow_when_tainted: false,
                expires_at: None,
                note: String::new(),
            },
            &now,
        )
        .unwrap();
    grants
        .bind(&grant, &[("tool:x".to_string(), "v1".to_string())].into())
        .unwrap();
    let mut n = 0;
    let mut submit = |payload: Value| {
        n += 1;
        let mut a = approval(&format!("versioned-{n}"));
        a.kind = "versioned".into();
        a.payload = payload;
        let id = q.submit(&a, &now).unwrap().id().to_string();
        q.decide(&id, true, "ok", &now).unwrap();
        id
    };
    let runs = || exec.runs.load(std::sync::atomic::Ordering::SeqCst);
    let set = |v: CurrentVersion| *exec.current.lock().unwrap() = v;

    // Same version: runs once.
    let id = submit(json!({PAYLOAD_VERSION_KEY: "v1"}));
    assert!(matches!(execute_approved(&db, &reg, &id, &now).unwrap(), ExecOutcome::Executed(_)));
    assert_eq!(runs(), 1);

    // No version recorded: cannot show it matches what was approved.
    let id = submit(json!({}));
    assert!(matches!(execute_approved(&db, &reg, &id, &now).unwrap(), ExecOutcome::Invalidated(_)));
    assert_eq!(q.get(&id).unwrap().status, ApprovalStatus::Invalidated);

    // Unavailable: a transient failure, the approval is not voided by it.
    set(CurrentVersion::Unavailable { reason: "unreachable".into() });
    let id = submit(json!({PAYLOAD_VERSION_KEY: "v1"}));
    assert!(matches!(execute_approved(&db, &reg, &id, &now).unwrap(), ExecOutcome::Failed(_)));
    assert_eq!(q.get(&id).unwrap().status, ApprovalStatus::Failed);
    assert!(!grants.list().unwrap()[0].revoked);

    // Changed: void, and grants bound to the old version go with it.
    set(current("v2"));
    let id = submit(json!({PAYLOAD_VERSION_KEY: "v1"}));
    assert!(matches!(execute_approved(&db, &reg, &id, &now).unwrap(), ExecOutcome::Invalidated(_)));
    let voided = q.get(&id).unwrap();
    assert_eq!(voided.status, ApprovalStatus::Invalidated);
    assert!(voided.note.contains("tool:x"), "{}", voided.note);
    assert!(grants.list().unwrap()[0].revoked);

    // Withdrawn (deleted, or not confirmed in its current form).
    set(CurrentVersion::Withdrawn { subject: "tool:x".into(), reason: "gone".into() });
    let id = submit(json!({PAYLOAD_VERSION_KEY: "v2"}));
    assert!(matches!(execute_approved(&db, &reg, &id, &now).unwrap(), ExecOutcome::Invalidated(_)));

    assert_eq!(runs(), 1, "no refused approval reached the executor");
    assert!(ActionLedger::new(&db).status("versioned-4").unwrap().is_none());
}

/// The gate runs after the version was read. Consent another process
/// gave meanwhile for a newer version is not the approval's, and stays.
#[test]
fn a_voided_approval_revokes_only_grants_at_its_own_version() {
    let exec = Arc::new(Versioned {
        current: std::sync::Mutex::new(CurrentVersion::Withdrawn { subject: "tool:x".into(), reason: "gone".into() }),
        runs: Default::default(),
    });
    let reg = ExecutorRegistry::new().with(exec.clone());
    let db = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&db);
    let now = hatch_core::time::now();
    let grants = hatch_policy::GrantStore::new(&db);
    let grant_at = |version: &str| {
        let id = grants
            .add(
                &hatch_policy::NewGrant {
                    class: hatch_policy::ActionClass::FetchWeb,
                    recipients: vec!["*".into()],
                    max_uses: None,
                    allow_when_tainted: false,
                    expires_at: None,
                    note: String::new(),
                },
                &now,
            )
            .unwrap();
        grants.bind(&id, &[("tool:x".to_string(), version.to_string())].into()).unwrap();
        id
    };
    let (old, newer) = (grant_at("v1"), grant_at("v2"));
    let revoked = |id: &str| grants.get(id).unwrap().unwrap().revoked;
    let mut n = 0;
    let mut void = |current: CurrentVersion| {
        *exec.current.lock().unwrap() = current;
        n += 1;
        let mut a = approval(&format!("own-version-{n}"));
        a.kind = "versioned".into();
        a.payload = json!({PAYLOAD_VERSION_KEY: "v1"});
        let id = q.submit(&a, &now).unwrap().id().to_string();
        q.decide(&id, true, "ok", &now).unwrap();
        assert!(matches!(execute_approved(&db, &reg, &id, &now).unwrap(), ExecOutcome::Invalidated(_)));
    };
    void(CurrentVersion::Withdrawn { subject: "tool:x".into(), reason: "gone".into() });
    assert!(revoked(&old));
    assert!(!revoked(&newer));
    void(current("v3"));
    assert!(!revoked(&newer), "a version the gate did not see is not its to void");
    assert_eq!(exec.runs.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// An executor whose last check, right before the effect, finds the
/// version changed: it switches what `current_version` reports to
/// `then` and refuses with `NotAttempted`, sending nothing.
struct LastMoment {
    current: std::sync::Mutex<CurrentVersion>,
    then: CurrentVersion,
}

impl ActionExecutor for LastMoment {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["last_moment"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "last_moment"
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        *self.current.lock().unwrap() = self.then.clone();
        Err(Error::not_attempted("changed just now"))
    }
    fn current_version(&self, _payload: &Value, _ctx: &ExecContext) -> CurrentVersion {
        self.current.lock().unwrap().clone()
    }
}

#[test]
fn a_last_moment_refusal_decides_like_the_version_gate() {
    let now = hatch_core::time::now();
    let run = |then: CurrentVersion, key: &str| {
        let db = Db::open_in_memory().unwrap();
        let grants = hatch_policy::GrantStore::new(&db);
        let grant = grants
            .add(
                &hatch_policy::NewGrant {
                    class: hatch_policy::ActionClass::FetchWeb,
                    recipients: vec!["*".into()],
                    max_uses: None,
                    allow_when_tainted: false,
                    expires_at: None,
                    note: String::new(),
                },
                &now,
            )
            .unwrap();
        grants.bind(&grant, &[("tool:x".to_string(), "v1".to_string())].into()).unwrap();
        let reg = ExecutorRegistry::new().with(Arc::new(LastMoment {
            current: std::sync::Mutex::new(current("v1")),
            then,
        }));
        let q = ApprovalQueue::new(&db);
        let mut a = approval(key);
        a.kind = "last_moment".into();
        a.payload = json!({PAYLOAD_VERSION_KEY: "v1"});
        let id = q.submit(&a, &now).unwrap().id().to_string();
        q.decide(&id, true, "ok", &now).unwrap();
        let outcome = execute_approved(&db, &reg, &id, &now).unwrap();
        let ledger = ActionLedger::new(&db).status(key).unwrap();
        (outcome, q.get(&id).unwrap().status, grants.list().unwrap()[0].revoked, ledger)
    };

    // A change confirmed only at the last moment voids the approval and
    // the grants bound to the old version, exactly as the gate would.
    let (outcome, status, revoked, ledger) =
        run(CurrentVersion::Withdrawn { subject: "tool:x".into(), reason: "gone".into() }, "lm-1");
    assert!(matches!(outcome, ExecOutcome::Invalidated(_)), "{outcome:?}");
    assert_eq!((status, revoked), (ApprovalStatus::Invalidated, true));
    // Nothing was sent: the attempt is closed, not left in progress.
    assert_eq!(ledger.as_deref(), Some("failed"));

    let (outcome, status, revoked, _) = run(current("v2"), "lm-2");
    assert!(matches!(outcome, ExecOutcome::Invalidated(_)), "{outcome:?}");
    assert_eq!((status, revoked), (ApprovalStatus::Invalidated, true));

    // Unknown right now: a transient failure; consent stands.
    let (outcome, status, revoked, _) = run(CurrentVersion::Unavailable { reason: "unreadable".into() }, "lm-3");
    assert!(matches!(outcome, ExecOutcome::Failed(_)), "{outcome:?}");
    assert_eq!((status, revoked), (ApprovalStatus::Failed, false));

    // Current again on the re-check: this attempt still did not run.
    let (outcome, status, revoked, ledger) = run(current("v1"), "lm-4");
    assert!(matches!(outcome, ExecOutcome::Failed(_)), "{outcome:?}");
    assert_eq!((status, revoked, ledger.as_deref()), (ApprovalStatus::Failed, false, Some("failed")));
}

/// An executor whose last check observes a withdrawal that a fresh
/// look no longer shows (the source changed back at once): only the
/// observation it hands back says so.
struct ChangedBack;

impl ActionExecutor for ChangedBack {
    fn write_target(&self, payload: &Value) -> hatch_tools::WriteTarget {
        hatch_tools::WriteTarget::at(&["changed_back"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "changed_back"
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        Err(Error::NotAttempted { reason: "withdrawn just now".into(), observed: Some(json!({"withdrawn": true})) })
    }
    fn current_version(&self, _payload: &Value, _ctx: &ExecContext) -> CurrentVersion {
        current("v1")
    }
    fn version_after_refusal(&self, payload: &Value, ctx: &ExecContext, observed: Option<&Value>) -> CurrentVersion {
        match observed.and_then(|o| o.get("withdrawn")) {
            Some(_) => CurrentVersion::Withdrawn { subject: "tool:x".into(), reason: "seen withdrawn".into() },
            None => self.current_version(payload, ctx),
        }
    }
}

#[test]
fn a_last_moment_observation_is_decided_from_itself_not_a_fresh_look() {
    let now = hatch_core::time::now();
    let db = Db::open_in_memory().unwrap();
    let grants = hatch_policy::GrantStore::new(&db);
    let grant = grants
        .add(
            &hatch_policy::NewGrant {
                class: hatch_policy::ActionClass::FetchWeb,
                recipients: vec!["*".into()],
                max_uses: None,
                allow_when_tainted: false,
                expires_at: None,
                note: String::new(),
            },
            &now,
        )
        .unwrap();
    grants.bind(&grant, &[("tool:x".to_string(), "v1".to_string())].into()).unwrap();
    let reg = ExecutorRegistry::new().with(Arc::new(ChangedBack));
    let q = ApprovalQueue::new(&db);
    let mut a = approval("cb-1");
    a.kind = "changed_back".into();
    a.payload = json!({PAYLOAD_VERSION_KEY: "v1"});
    let id = q.submit(&a, &now).unwrap().id().to_string();
    q.decide(&id, true, "ok", &now).unwrap();
    let outcome = execute_approved(&db, &reg, &id, &now).unwrap();
    assert!(matches!(outcome, ExecOutcome::Invalidated(_)), "{outcome:?}");
    assert_eq!(q.get(&id).unwrap().status, ApprovalStatus::Invalidated);
    assert!(grants.list().unwrap()[0].revoked);
}
