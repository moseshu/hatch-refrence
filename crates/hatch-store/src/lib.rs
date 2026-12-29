//! `hatch-store` — persistence layer.
//!
//! One SQLite file holds every domain (mail, calendar, memory, approvals,
//! workflows, sessions). Domain crates own their queries; this crate owns the
//! connection, the schema and the append-only audit log.

mod corrections;
pub mod lineage;
mod schema;

use hatch_core::time::{now, to_rfc3339};
use hatch_core::{Error, Result};
use parking_lot::{Mutex, ReentrantMutex, ReentrantMutexGuard};
pub use rusqlite;
pub use rusqlite::{params, Connection, OptionalExtension, Row};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Current schema version written to `meta`.
pub const SCHEMA_VERSION: i64 = 37;

/// Map rusqlite errors into the workspace error type.
pub trait DbResultExt<T> {
    fn db(self) -> Result<T>;
}

impl<T> DbResultExt<T> for rusqlite::Result<T> {
    fn db(self) -> Result<T> {
        self.map_err(|e| Error::Storage(e.to_string()))
    }
}

/// Handle to the hatch database.
///
/// The connection sits behind a re-entrant mutex so one `Db` can be shared by
/// threads (parallel sub-agents) while nested calls on the same thread — a
/// repository method called inside [`Db::transaction`] — never self-deadlock.
pub struct Db {
    conn: ReentrantMutex<Connection>,
    /// The sandboxes of an in-memory database, which live as long as it does.
    sandboxes: Mutex<HashMap<String, Arc<Db>>>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Db")
    }
}

/// Locked connection handle returned by [`Db::conn`].
pub type ConnGuard<'a> = ReentrantMutexGuard<'a, Connection>;

/// One row of the audit log.
#[derive(Debug, Clone)]
pub struct AuditEntry {
    pub id: i64,
    pub ts: String,
    pub actor: String,
    pub event: String,
    pub detail: String,
}

impl Db {
    /// Open (and migrate) a database file, creating parent directories.
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path).db()?;
        conn.pragma_update(None, "journal_mode", "WAL").db()?;
        Self::init(conn)
    }

    /// In-memory database for tests and evaluation sandboxes.
    pub fn open_in_memory() -> Result<Db> {
        Self::init(Connection::open_in_memory().db()?)
    }

    /// A separate database for made-up data (a fixture world's mail,
    /// calendar, contacts and memory), so that none of it is ever found in
    /// this one, which holds the user's. The same name is the same database,
    /// also after a restart: a file under `fixtures/` next to this one.
    pub fn sandbox(&self, name: &str) -> Result<Arc<Db>> {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
            return Err(Error::Invalid(format!("sandbox name {name:?}")));
        }
        let file = self.conn().path().filter(|p| !p.is_empty()).map(PathBuf::from);
        if let Some(file) = file {
            let dir = file.with_file_name("fixtures");
            return Ok(Arc::new(Db::open(&dir.join(format!("{name}.db")))?));
        }
        let mut kept = self.sandboxes.lock();
        if let Some(db) = kept.get(name) {
            return Ok(Arc::clone(db));
        }
        let db = Arc::new(Db::open_in_memory()?);
        kept.insert(name.to_string(), Arc::clone(&db));
        Ok(db)
    }

    fn init(conn: Connection) -> Result<Db> {
        conn.pragma_update(None, "foreign_keys", "ON").db()?;
        conn.busy_timeout(std::time::Duration::from_secs(5)).db()?;
        let db = Db {
            conn: ReentrantMutex::new(conn),
            sandboxes: Mutex::new(HashMap::new()),
        };
        db.migrate()?;
        Ok(db)
    }

    /// Apply the schema. Idempotent.
    pub fn migrate(&self) -> Result<()> {
        // Serialize openers and commit DDL, data recovery and its completion
        // marker together. A failed migration must be safe to open again.
        self.transaction(|c| self.migrate_in(c))
    }

    fn migrate_in(&self, c: &Connection) -> Result<()> {
        let exists = |table: &str| -> Result<bool> {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                params![table],
                |r| r.get(0),
            )
            .db()
        };
        // Some earlier builds committed the tables before backfilling
        // them. Table existence alone is not proof of completed recovery.
        let had_firings = exists("job_firings")?;
        let had_corrections = exists("approval_corrections")?;
        let had_sources = exists("origin_sources")?;
        let had_write_sources = exists("write_sources")?;
        c.execute_batch(schema::SCHEMA).db()?;
        // Column added in schema v7: existing databases created the table
        // without it, and `CREATE TABLE IF NOT EXISTS` never alters them.
        let has_goal_id: bool = {
            let mut st = c.prepare("PRAGMA table_info(worker_outputs)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "goal_id")
        };
        if !has_goal_id {
            c.execute(
                "ALTER TABLE worker_outputs ADD COLUMN goal_id TEXT NOT NULL DEFAULT ''",
                [],
            )
            .db()?;
        }
        // Column added in schema v8: the child process pid, so a later
        // process can tell a still-running child from a stale record.
        let has_child_pid: bool = {
            let mut st = c.prepare("PRAGMA table_info(subagent_runs)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "child_pid")
        };
        if !has_child_pid {
            c.execute(
                "ALTER TABLE subagent_runs ADD COLUMN child_pid INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .db()?;
        }
        // Columns added in schema v9 (memory depth P2): salience defaults
        // to 0.5 (neutral) for old claims; last_used_at stays NULL (never
        // used — ranking falls back to created_at).
        for (column, ddl) in [
            (
                "salience",
                "ALTER TABLE claims ADD COLUMN salience REAL NOT NULL DEFAULT 0.5",
            ),
            (
                "last_used_at",
                "ALTER TABLE claims ADD COLUMN last_used_at TEXT",
            ),
        ] {
            let has: bool = {
                let mut st = c.prepare("PRAGMA table_info(claims)").db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == column)
            };
            if !has {
                c.execute(ddl, []).db()?;
            }
        }
        // Columns added in schema v10 (P1 D1): the plan's durable goal,
        // the id of the step execution has reached ('' = none yet /
        // finished), and its milestones as a JSON array (default '[]').
        // Old plans get the documented defaults; no separate table.
        for (column, ddl) in [
            (
                "goal",
                "ALTER TABLE plans ADD COLUMN goal TEXT NOT NULL DEFAULT ''",
            ),
            (
                "current_step",
                "ALTER TABLE plans ADD COLUMN current_step TEXT NOT NULL DEFAULT ''",
            ),
            (
                "milestones_json",
                "ALTER TABLE plans ADD COLUMN milestones_json TEXT NOT NULL DEFAULT '[]'",
            ),
        ] {
            let has: bool = {
                let mut st = c.prepare("PRAGMA table_info(plans)").db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == column)
            };
            if !has {
                c.execute(ddl, []).db()?;
            }
        }
        // Columns added in schema v12 (M0): the execution lease and the
        // structured blocking reason on `tasks`, and the plan revision
        // on `plans`. Old rows get the documented defaults (no lease,
        // not blocked, plan version 1); the lease is only meaningful
        // once a worker claims the task with `TaskStore::start`.
        for (table, column, ddl) in [
            (
                "tasks",
                "lease_owner",
                "ALTER TABLE tasks ADD COLUMN lease_owner TEXT NOT NULL DEFAULT ''",
            ),
            (
                "tasks",
                "lease_generation",
                "ALTER TABLE tasks ADD COLUMN lease_generation INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "tasks",
                "lease_ttl_secs",
                "ALTER TABLE tasks ADD COLUMN lease_ttl_secs INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "tasks",
                "lease_expires_at",
                "ALTER TABLE tasks ADD COLUMN lease_expires_at TEXT NOT NULL DEFAULT ''",
            ),
            (
                "tasks",
                "blocked_kind",
                "ALTER TABLE tasks ADD COLUMN blocked_kind TEXT NOT NULL DEFAULT ''",
            ),
            (
                "plans",
                "version",
                "ALTER TABLE plans ADD COLUMN version INTEGER NOT NULL DEFAULT 1",
            ),
        ] {
            let has: bool = {
                let mut st = c.prepare(&format!("PRAGMA table_info({table})")).db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == column)
            };
            if !has {
                c.execute(ddl, []).db()?;
            }
        }
        // Columns added in schema v13 (M1): the task's plan link and
        // revision (`plan_id` names the hatch-plan plan when the task
        // runs one; `plan_version` is the §10.2 version commands carry
        // and approvals are bound to), and the model-call budget
        // (`max_model_calls`, 0 = unlimited). Old rows get plan version
        // 1 and no budget — the over-budget path never triggers for them.
        for (table, column, ddl) in [
            (
                "tasks",
                "plan_id",
                "ALTER TABLE tasks ADD COLUMN plan_id TEXT NOT NULL DEFAULT ''",
            ),
            (
                "tasks",
                "plan_version",
                "ALTER TABLE tasks ADD COLUMN plan_version INTEGER NOT NULL DEFAULT 1",
            ),
            (
                "tasks",
                "max_model_calls",
                "ALTER TABLE tasks ADD COLUMN max_model_calls INTEGER NOT NULL DEFAULT 0",
            ),
        ] {
            let has: bool = {
                let mut st = c.prepare(&format!("PRAGMA table_info({table})")).db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == column)
            };
            if !has {
                c.execute(ddl, []).db()?;
            }
        }
        // Columns added in schema v14 (task 5): the per-step acceptance
        // (`expected`) on `task_steps`, mirroring the plan's expected so
        // the planning list can show what each step must produce without
        // joining the plan. Old rows get '' (no acceptance recorded).
        let has_expected: bool = {
            let mut st = c.prepare("PRAGMA table_info(task_steps)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "expected")
        };
        if !has_expected {
            c.execute(
                "ALTER TABLE task_steps ADD COLUMN expected TEXT NOT NULL DEFAULT ''",
                [],
            )
            .db()?;
        }
        // Column added in schema v15 (M2): the task's mail source
        // (`fixture` for an eval world, `gmail` for a real-account
        // run; '' for tasks created before v15, which are fixture
        // tasks). An approval bound to a task is executed with the
        // task's sender — without this, `approvals approve` would
        // always use the fixture outbox and a Gmail invite would
        // silently land in a file instead of being sent.
        let has_source: bool = {
            let mut st = c.prepare("PRAGMA table_info(tasks)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "source")
        };
        if !has_source {
            c.execute(
                "ALTER TABLE tasks ADD COLUMN source TEXT NOT NULL DEFAULT ''",
                [],
            )
            .db()?;
        }
        // What a task runs as. Tasks from before the column keep ''
        // (not recorded).
        let has_identity: bool = {
            let mut st = c.prepare("PRAGMA table_info(tasks)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "run_identity")
        };
        if !has_identity {
            c.execute(
                "ALTER TABLE tasks ADD COLUMN run_identity TEXT NOT NULL DEFAULT ''",
                [],
            )
            .db()?;
        }
        // Columns added in schema v16 (task 6): how a step failed
        // (`plan_steps` and its `task_steps` mirror). Old rows get ''
        // (not failed); only a failure recording writes a kind.
        for (table, ddl) in [
            (
                "plan_steps",
                "ALTER TABLE plan_steps ADD COLUMN failure_kind TEXT NOT NULL DEFAULT ''",
            ),
            (
                "task_steps",
                "ALTER TABLE task_steps ADD COLUMN failure_kind TEXT NOT NULL DEFAULT ''",
            ),
        ] {
            let has: bool = {
                let mut st = c.prepare(&format!("PRAGMA table_info({table})")).db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == "failure_kind")
            };
            if !has {
                c.execute(ddl, []).db()?;
            }
        }
        // Columns added in schema v18 (task 8): the task a notification
        // belongs to and what kind of task event it is. Old rows get ''
        // (not task-linked); the inbox filters on these columns.
        for (table, column, ddl) in [
            (
                "notifications",
                "task_id",
                "ALTER TABLE notifications ADD COLUMN task_id TEXT NOT NULL DEFAULT ''",
            ),
            (
                "notifications",
                "kind",
                "ALTER TABLE notifications ADD COLUMN kind TEXT NOT NULL DEFAULT ''",
            ),
        ] {
            let has: bool = {
                let mut st = c.prepare(&format!("PRAGMA table_info({table})")).db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == column)
            };
            if !has {
                c.execute(ddl, []).db()?;
            }
        }
        // Column added in schema v21 (P1 generic orchestration): the
        // ledger subtask a sub-agent run is bound to (`""` = an
        // ordinary, unbound run). The binding is written when the
        // `delegate` call starts the run and read back when the run
        // finishes, so a chat delegation lands in the same
        // task-7 ledger as a worker-spawned child. Old runs get ''
        // (unbound); nothing re-reads them.
        let has_subtask_id: bool = {
            let mut st = c.prepare("PRAGMA table_info(subagent_runs)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "subtask_id")
        };
        if !has_subtask_id {
            c.execute(
                "ALTER TABLE subagent_runs ADD COLUMN subtask_id TEXT NOT NULL DEFAULT ''",
                [],
            )
            .db()?;
        }
        // Column added in schema v23 (cross-step acceptance): the
        // plan's task-level acceptance contract as a JSON array.
        // Old plans get '[]' (no task-level conditions), which keeps
        // their completion contracts byte-identical.
        let has_acceptance: bool = {
            let mut st = c.prepare("PRAGMA table_info(plans)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "acceptance_json")
        };
        if !has_acceptance {
            c.execute(
                "ALTER TABLE plans ADD COLUMN acceptance_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )
            .db()?;
        }
        // Columns added in schema v24 (L0 intent gate): the decision
        // batch's turn context on `task_units`. Old units keep the
        // '' / 0 defaults, which the resume path reads as "context
        // missing" (no verdict reuse for those). The intent_verdicts
        // table is new and comes from the schema batch.
        for (column, ddl) in [
            (
                "turn_id",
                "ALTER TABLE task_units ADD COLUMN turn_id TEXT NOT NULL DEFAULT ''",
            ),
            (
                "intent_digest",
                "ALTER TABLE task_units ADD COLUMN intent_digest TEXT NOT NULL DEFAULT ''",
            ),
            (
                "batch_taint",
                "ALTER TABLE task_units ADD COLUMN batch_taint INTEGER NOT NULL DEFAULT 0",
            ),
        ] {
            let has: bool = {
                let mut st = c.prepare("PRAGMA table_info(task_units)").db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == column)
            };
            if !has {
                c.execute(ddl, []).db()?;
            }
        }
        // Column added in schema v25: local calendar events carry
        // their attendee list (JSON array of addresses), so the
        // readback evidence can name the roster — before this, a
        // local event silently dropped its attendees and cross-step
        // checks against "all attendees" could never be decided.
        {
            let has: bool = {
                let mut st = c.prepare("PRAGMA table_info(calendar_events)").db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == "attendees_json")
            };
            if !has {
                c.execute(
                    "ALTER TABLE calendar_events ADD COLUMN attendees_json TEXT NOT NULL DEFAULT '[]'",
                    [],
                )
                .db()?;
            }
        }
        // Column added in schema v26 (review round 2, P1): the turn
        // that asked an `ask_user` question, so clarifications are
        // bound to one turn instead of leaking across turns that
        // share an origin and a whole-second timestamp. Old rows get
        // '' (unbound); an unbound answer never matches a real turn.
        let has_turn_id: bool = {
            let mut st = c.prepare("PRAGMA table_info(approvals)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "turn_id")
        };
        if !has_turn_id {
            c.execute(
                "ALTER TABLE approvals ADD COLUMN turn_id TEXT NOT NULL DEFAULT ''",
                [],
            )
            .db()?;
        }
        // Column added in schema v26 (review round 2, P2): the
        // composed intent text on `task_units`, so a resumed worker
        // judges the recorded batch against the same intent the
        // turn decided with instead of the raw prompt. Old units
        // get '' (no recorded intent); resume falls back to the
        // raw prompt for those, as before.
        let has_intent_text: bool = {
            let mut st = c.prepare("PRAGMA table_info(task_units)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "intent_text")
        };
        if !has_intent_text {
            c.execute(
                "ALTER TABLE task_units ADD COLUMN intent_text TEXT NOT NULL DEFAULT ''",
                [],
            )
            .db()?;
        }
        // Column added in schema v27 (review round 3, P1): the
        // in-turn step index of the decision batch, so unit reuse
        // keys on the batch itself instead of on call ids alone.
        // Old units get -1 (no recorded step); a real step is
        // never negative, so an old unit never matches a new
        // decision.
        let has_batch_step: bool = {
            let mut st = c.prepare("PRAGMA table_info(task_units)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "batch_step")
        };
        if !has_batch_step {
            c.execute(
                "ALTER TABLE task_units ADD COLUMN batch_step INTEGER NOT NULL DEFAULT -1",
                [],
            )
            .db()?;
        }
        // Column added in schema v28 (review round 4, P2): the
        // origin the turn dispatched with, so resume dispatches
        // under the same origin instead of inventing
        // task:<unit_seq>. Old units get '' and recover their origin
        // from the task's chat session.
        let has_origin: bool = {
            let mut st = c.prepare("PRAGMA table_info(task_units)").db()?;
            let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .db()?
                .iter()
                .any(|n| n == "origin")
        };
        if !has_origin {
            c.execute(
                "ALTER TABLE task_units ADD COLUMN origin TEXT NOT NULL DEFAULT ''",
                [],
            )
            .db()?;
        }
        // v33: calls answered by the offline script, apart from the calls to
        // a model that the budget is for. Only what the records prove moves:
        // tasks on record as scripted, and batches carrying the script's own
        // call ids, unless a run reserved a real call ('usage'). A task whose
        // driver was never recorded may have run either way, so its count
        // stays and is marked as undetermined. A fixture world proves
        // nothing: `task run --live` used one too.
        let unit_columns = {
            let mut st = c.prepare("PRAGMA table_info(task_units)").db()?;
            let columns = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            columns.collect::<rusqlite::Result<Vec<_>>>().db()?
        };
        if !unit_columns.iter().any(|n| n == "simulated_calls") {
            c.execute_batch(
                r#"ALTER TABLE task_units ADD COLUMN simulated_calls INTEGER NOT NULL DEFAULT 0;
                UPDATE task_units SET simulated_calls = model_calls, model_calls = 0
                 WHERE (task_id IN (SELECT task_id FROM task_run_params WHERE params_json LIKE '%"driver":"scripted"%')
                        OR (step_id = 'gather' AND calls_json LIKE '%"id":"c-cal"%' AND calls_json LIKE '%"id":"c-mail"%'))
                   AND task_id NOT IN (SELECT task_id FROM task_units WHERE step_id = 'usage')
                   AND task_id NOT IN (SELECT task_id FROM task_run_params WHERE params_json LIKE '%"driver":"live"%');"#,
            )
            .db()?;
        }
        if !unit_columns.iter().any(|n| n == "undetermined_calls") {
            c.execute_batch(
                r#"ALTER TABLE task_units ADD COLUMN undetermined_calls INTEGER NOT NULL DEFAULT 0;
                UPDATE task_units SET undetermined_calls = model_calls
                 WHERE step_id != 'usage'
                   AND task_id NOT IN (SELECT task_id FROM task_run_params WHERE params_json LIKE '%"driver":"live"%');"#,
            )
            .db()?;
        }
        // v35: whose mail a triage run sorted. The receipts of runs from
        // before say so; a run that never finished has none and keeps ''.
        let has_run_account = {
            let mut st = c.prepare("PRAGMA table_info(workflow_runs)").db()?;
            let columns = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            columns.collect::<rusqlite::Result<Vec<_>>>().db()?.iter().any(|n| n == "account")
        };
        if !has_run_account {
            c.execute_batch(
                "ALTER TABLE workflow_runs ADD COLUMN account TEXT NOT NULL DEFAULT '';
                UPDATE workflow_runs SET account =
                    COALESCE(json_extract(CASE WHEN json_valid(receipt) THEN receipt END, '$.source'), '');",
            )
            .db()?;
        }
        // v29: historical verdicts have no per-attempt timing.
        let has_attempts = {
            let mut st = c.prepare("PRAGMA table_info(intent_verdicts)").db()?;
            let columns = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            columns.collect::<rusqlite::Result<Vec<_>>>().db()?.iter().any(|n| n == "attempts_json")
        };
        if !has_attempts {
            c.execute(
                "ALTER TABLE intent_verdicts ADD COLUMN attempts_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )
            .db()?;
        }
        // v31: standing grants bind to the versions they were used
        // under (policy, tool definition). Old grants start unbound and
        // bind on their next use.
        let has_bindings = {
            let mut st = c.prepare("PRAGMA table_info(grants)").db()?;
            let columns = st.query_map([], |r| r.get::<_, String>(1)).db()?;
            columns.collect::<rusqlite::Result<Vec<_>>>().db()?.iter().any(|n| n == "bindings_json")
        };
        if !has_bindings {
            c.execute(
                "ALTER TABLE grants ADD COLUMN bindings_json TEXT NOT NULL DEFAULT '{}'",
                [],
            )
            .db()?;
        }
        // Step claims record the approved snapshot they were taken under,
        // the call that took them, and the operation a blocked step waits
        // on. A database created before these columns existed gets them
        // empty (no snapshot, call or blocking operation recorded).
        for (column, ddl) in [
            (
                "basis",
                "ALTER TABLE step_claims ADD COLUMN basis TEXT NOT NULL DEFAULT ''",
            ),
            (
                "call_ref",
                "ALTER TABLE step_claims ADD COLUMN call_ref TEXT NOT NULL DEFAULT ''",
            ),
            (
                "blocked_by",
                "ALTER TABLE step_claims ADD COLUMN blocked_by TEXT NOT NULL DEFAULT ''",
            ),
        ] {
            let has: bool = {
                let mut st = c.prepare("PRAGMA table_info(step_claims)").db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == column)
            };
            if !has {
                c.execute(ddl, []).db()?;
            }
        }
        // The operation each scheduled run carried out. Runs recorded
        // before the column existed keep '' (operation not recorded).
        {
            let has: bool = {
                let mut st = c.prepare("PRAGMA table_info(job_runs)").db()?;
                let rows = st.query_map([], |r| r.get::<_, String>(1)).db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .db()?
                    .iter()
                    .any(|n| n == "operation")
            };
            if !has {
                c.execute("ALTER TABLE job_runs ADD COLUMN operation TEXT NOT NULL DEFAULT ''", [])
                    .db()?;
            }
        }
        // The index lives here, not in the schema batch: the batch runs
        // before these ALTERs, and on a pre-v18 database the columns do
        // not exist yet when it runs.
        c.execute(
            "CREATE INDEX IF NOT EXISTS notifications_task ON notifications(task_id, delivered)",
            [],
        )
        .db()?;
        // Here for the same reason: both read columns the ALTERs add.
        c.execute("CREATE INDEX IF NOT EXISTS task_units_turn ON task_units(turn_id)", [])
            .db()?;
        let binds_turns: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = 'approvals_of_task_turns')",
                [],
                |r| r.get(0),
            )
            .db()?;
        if !binds_turns {
            c.execute_batch(schema::BIND_TASK_TURN_APPROVALS).db()?;
        }
        c.execute(
            "INSERT INTO meta(key, value) VALUES('schema_version', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SCHEMA_VERSION.to_string()],
        )
        .db()?;
        c.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('build', ?1)",
            params![hatch_core::BUILD_TAG],
        )
        .db()?;
        // The table alone does not tell: early v36 builds recorded wrong
        // roots with it, or (`_v1`) left the entries of a conversation apart.
        const CORRECTIONS: &str = "approval_corrections_recorded_v2";
        if !had_corrections || self.meta(CORRECTIONS)?.as_deref() != Some("1") {
            corrections::record_old(c)?;
            self.set_meta(CORRECTIONS, "1")?;
        }
        const SOURCES: &str = "origin_sources_recorded_v1";
        if !had_sources || self.meta(SOURCES)?.as_deref() != Some("1") {
            lineage::record_old(c)?;
            self.set_meta(SOURCES, "1")?;
        }
        // After the sources they are traced by.
        const WRITE_SOURCES: &str = "write_sources_recorded_v1";
        if !had_write_sources || self.meta(WRITE_SOURCES)?.as_deref() != Some("1") {
            lineage::record_old_writes(c)?;
            self.set_meta(WRITE_SOURCES, "1")?;
        }
        const RECOVERED: &str = "job_firings_recovered_v1";
        if !had_firings || self.meta(RECOVERED)?.as_deref() != Some("1") {
            self.recover_unfinished_firings(None)?;
            self.set_meta(RECOVERED, "1")?;
        }
        Ok(())
    }

    /// Give each unfinished scheduled firing of a database from before
    /// firings were recorded (`job_firings`) the operation its runs carried
    /// out, so its retry does not run again what an earlier attempt already
    /// did. A job's firing is unfinished when it was waiting for a retry
    /// (failures counted, or its last run cancelled) or its latest
    /// scheduled run was cancelled or never ended (its process stopped).
    /// Its operation is the one the versions before used: the first of
    /// the scheduled runs, in its whole history, that failed, was
    /// cancelled or never ended since the last one that completed (manual
    /// runs and missed firings neither start nor break that streak). An
    /// unfinished firing whose operation cannot be found is not guessed:
    /// the job is paused, for the user to check what it did before
    /// enabling it again. One transaction.
    pub fn recover_unfinished_firings(&self, only_job: Option<&str>) -> Result<()> {
        self.transaction(|c| {
            let jobs: Vec<(String, String, i64, String)> = {
                let mut st = c
                    .prepare("SELECT id, name, consecutive_failures, last_status FROM jobs \
                              WHERE (?1 IS NULL OR jobs.id = ?1) AND NOT EXISTS \
                              (SELECT 1 FROM job_firings f WHERE f.job_id = jobs.id)")
                    .db()?;
                let rows = st
                    .query_map(params![only_job], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .db()?;
                rows.collect::<rusqlite::Result<Vec<_>>>().db()?
            };
            let at = to_rfc3339(&now());
            for (job, name, failures, last_status) in jobs {
                // The streak of unfinished scheduled runs, newest first.
                let mut streak: Vec<(String, Option<String>, String)> = Vec::new();
                {
                    let mut st = c
                        .prepare(
                            "SELECT id, scheduled_for, status, trigger FROM job_runs WHERE job_id = ?1 \
                             ORDER BY started_at DESC, rowid DESC",
                        )
                        .db()?;
                    let rows = st
                        .query_map(params![job], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                            ))
                        })
                        .db()?;
                    for row in rows {
                        let (id, scheduled_for, status, trigger) = row.db()?;
                        if trigger == "manual" || status == "missed" {
                            continue;
                        }
                        if !matches!(status.as_str(), "failed" | "cancelled" | "running") {
                            break;
                        }
                        streak.push((id, scheduled_for, status));
                    }
                }
                let latest_open = streak
                    .first()
                    .is_some_and(|(_, _, status)| status != "failed");
                let pending = failures > 0 || last_status == "cancelled" || latest_open;
                if !pending {
                    continue;
                }
                match (streak.first(), streak.last()) {
                    (Some((_, _, state)), Some((head, scheduled_for, _))) => {
                        c.execute(
                            "INSERT OR IGNORE INTO job_firings(job_id, operation, scheduled_for, state, attempts, updated_at) \
                             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                            params![job, head, scheduled_for, state, streak.len() as i64, at],
                        )
                        .db()?;
                        c.execute(
                            "INSERT INTO audit(ts, actor, event, detail) VALUES(?1, 'scheduler', 'job_firing_recovered', ?2)",
                            params![at, format!("{name}: unfinished firing carries operation {head}")],
                        )
                        .db()?;
                    }
                    _ => {
                        let reason = "升级前有未完成的定时触发，无法确定它此前执行过什么；已暂停，请核对后用 `hatch jobs enable` 重新启用";
                        c.execute(
                            "UPDATE jobs SET enabled = 0, disabled_reason = ?2 WHERE id = ?1",
                            params![job, reason],
                        )
                        .db()?;
                        c.execute(
                            "INSERT INTO audit(ts, actor, event, detail) VALUES(?1, 'scheduler', 'job_paused_on_upgrade', ?2)",
                            params![at, format!("{name}: unfinished firing with no recorded run")],
                        )
                        .db()?;
                    }
                }
            }
            Ok(())
        })
    }

    /// Locked connection for domain repositories. Hold it only for the
    /// duration of the queries — never across a model call or a sleep.
    pub fn conn(&self) -> ConnGuard<'_> {
        self.conn.lock()
    }

    /// Run `f` inside a transaction; rolls back on error. Other threads are
    /// kept out for the whole transaction.
    ///
    /// Called inside another transaction (on the same thread), `f` runs in
    /// a savepoint of the enclosing one: an error rolls back only `f`'s
    /// writes, and nothing is committed until the outermost transaction
    /// commits. So operations that are each atomic compose into one
    /// atomic change of several records.
    pub fn transaction<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let c = self.conn();
        if !c.is_autocommit() {
            c.execute_batch("SAVEPOINT nested").db()?;
            return match f(&c) {
                Ok(v) => {
                    c.execute_batch("RELEASE nested").db()?;
                    Ok(v)
                }
                Err(e) => {
                    let _ = c.execute_batch("ROLLBACK TO nested; RELEASE nested");
                    Err(e)
                }
            };
        }
        c.execute_batch("BEGIN IMMEDIATE").db()?;
        match f(&c) {
            Ok(v) => {
                c.execute_batch("COMMIT").db()?;
                Ok(v)
            }
            Err(e) => {
                let _ = c.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Append to the audit log. Callers must never put secrets in `detail`.
    pub fn audit(&self, actor: &str, event: &str, detail: &str) -> Result<()> {
        let detail = hatch_core::secrets::redact(detail);
        self.conn()
            .execute(
                "INSERT INTO audit(ts, actor, event, detail) VALUES(?1, ?2, ?3, ?4)",
                params![to_rfc3339(&now()), actor, event, detail],
            )
            .db()?;
        Ok(())
    }

    /// Most recent audit entries, newest first.
    pub fn audit_tail(&self, limit: usize) -> Result<Vec<AuditEntry>> {
        let c = self.conn();
        let mut st = c
            .prepare("SELECT id, ts, actor, event, detail FROM audit ORDER BY id DESC LIMIT ?1")
            .db()?;
        let rows = st
            .query_map(params![limit as i64], |r| {
                Ok(AuditEntry {
                    id: r.get(0)?,
                    ts: r.get(1)?,
                    actor: r.get(2)?,
                    event: r.get(3)?,
                    detail: r.get(4)?,
                })
            })
            .db()?;
        rows.collect::<rusqlite::Result<Vec<_>>>().db()
    }

    /// Read a `meta` value.
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        self.conn()
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()
            .db()
    }

    /// Write a `meta` value.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn()
            .execute(
                "INSERT INTO meta(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .db()?;
        Ok(())
    }

    /// Delete a `meta` value (missing keys are a no-op).
    pub fn delete_meta(&self, key: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM meta WHERE key = ?1", params![key])
            .db()?;
        Ok(())
    }

    /// Row count of a table — used by `hatch doctor`.
    pub fn count(&self, table: &str) -> Result<i64> {
        if !schema::TABLES.contains(&table) {
            return Err(Error::Invalid(format!("unknown table {table}")));
        }
        self.conn()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .db()
    }

    /// All table names known to the schema.
    pub fn tables() -> &'static [&'static str] {
        schema::TABLES
    }
}

#[cfg(test)]
#[path = "../tests/unit/lib.rs"]
mod tests;
