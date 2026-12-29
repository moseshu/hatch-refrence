//! [`TaskStore`]: tasks in SQLite, next to approvals and sessions.
//!
//! The store owns the state machine: every transition checks the current
//! status first (see [`TaskStatus::can_transition_to`]), so an illegal
//! move is rejected, never silently applied. `create` is idempotent on
//! `idempotency_key`: re-submitting the same key returns the existing row.
//!
//! Atomic claim, M0 (schema v12): `start` / `retry` / `unblock` issue
//! an execution lease — one UPDATE conditioned on the expected source
//! status (`WHERE id = ? AND status = 'queued'`), so two workers racing
//! to claim the same task cannot both win: the loser's UPDATE matches
//! zero rows. The lease (owner + generation + expiry) is then the
//! credential for every guarded write: `heartbeat` and the `running`
//! transitions (`finish` / `fail` / `wait` / `block`) take the caller's
//! [`Lease`] and their UPDATEs are conditioned on owner + generation,
//! so a stale owner (superseded by `reclaim` after its lease expired)
//! writes nothing. Control-plane callers (reconcile, user cancel) pass
//! `None` — they hold no lease and need none.
//!
//! Startup reconcile ([`TaskStore::reconcile`]) converges tasks a previous
//! process left in `running`:
//! * heartbeat fresh (younger than `stale_after_secs`) → still owned, leave it;
//! * heartbeat stale and retries left → `waiting` (the system retries it);
//! * heartbeat stale and retries exhausted → `failed` (finished, with a note).
//!
//! An unparseable heartbeat counts as stale — a corrupt timestamp must not
//! pin a task in `running` forever. `waiting` / `blocked` / `queued` are
//! never touched: `waiting` is already retryable, `blocked` waits on
//! something external by design, and `queued` never started. Reconcile is
//! best-effort at the call sites (a DB error never fails a turn or a
//! daemon start); it only returns `Err` to its direct callers, who decide.

use crate::task::{BlockedKind, Lease, Task, TaskStatus};
use chrono::Duration;
use hatch_core::ids;
use hatch_core::time::{parse_rfc3339, to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_store::{params, Db, DbResultExt, OptionalExtension};

/// A `running` task whose heartbeat is older than this is presumed dead
/// at startup reconcile. Thirty minutes: the daemon ticks in seconds and
/// a task doing real work is expected to heartbeat far more often (D7
/// defines the live cadence); the threshold is generous on purpose — the
/// reconcile is a startup safety net, not a liveness probe.
pub const DEFAULT_STALE_AFTER_SECS: u64 = 1800;

/// What [`TaskStore::reconcile`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// `running` tasks examined.
    pub examined: usize,
    /// Stale tasks put back to `waiting` for a retry.
    pub revived: usize,
    /// Stale tasks failed (retries exhausted).
    pub failed: usize,
}

impl ReconcileReport {
    /// Whether anything converged (worth logging at startup).
    pub fn changed(&self) -> bool {
        self.revived + self.failed > 0
    }
}

const COLS: &str = "id, kind, title, owner, parent_task, status, retries, max_retries, last_heartbeat, idempotency_key, error, created_at, updated_at, finished_at, lease_owner, lease_generation, lease_ttl_secs, lease_expires_at, blocked_kind, plan_id, plan_version, max_model_calls, source, run_identity";

fn row(r: &hatch_store::Row) -> hatch_store::rusqlite::Result<Task> {
    Ok(Task {
        id: r.get(0)?,
        kind: r.get(1)?,
        title: r.get(2)?,
        owner: r.get(3)?,
        parent_task: r.get(4)?,
        status: TaskStatus::parse(&r.get::<_, String>(5)?),
        retries: r.get::<_, i64>(6)? as u32,
        max_retries: r.get::<_, i64>(7)? as u32,
        last_heartbeat: r.get(8)?,
        idempotency_key: r.get::<_, Option<String>>(9)?.filter(|k| !k.is_empty()),
        error: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        finished_at: r.get(13)?,
        lease_owner: r.get(14)?,
        lease_generation: r.get::<_, i64>(15)? as u64,
        lease_ttl_secs: r.get::<_, i64>(16)? as u64,
        lease_expires_at: r.get(17)?,
        blocked_kind: BlockedKind::parse(&r.get::<_, String>(18)?),
        plan_id: r.get(19)?,
        plan_version: r.get::<_, i64>(20)? as u64,
        max_model_calls: r.get::<_, i64>(21)? as u64,
        source: r.get(22)?,
        run_identity: r.get(23)?,
    })
}

pub struct TaskStore<'a> {
    db: &'a Db,
}

/// What [`TaskStore::create_with_params`] did: a fresh row, the same
/// row for a repeated key, or a conflict for a reused key with
/// different content.
#[derive(Clone, Debug, PartialEq)]
pub enum CreateOutcome {
    Created(Task),
    Duplicate(Task),
    Conflict { existing_id: String },
}

/// Load one task on a transaction's connection (store methods must
/// not be called inside a transaction — they take the same lock).
fn load_in(c: &hatch_store::Connection, id: &str) -> Result<Task> {
    c.query_row(
        &format!("SELECT {COLS} FROM tasks WHERE id = ?1"),
        params![id],
        row,
    )
    .optional()
    .db()?
    .ok_or_else(|| Error::NotFound(format!("task {id} 不存在")))
}

/// Inside a transaction: resolve a task by idempotency key against a
/// candidate payload hash. `None` means no row with that key exists
/// yet. A stored hash that matches is a `Duplicate`; a stored hash
/// that differs is a `Conflict`; a task row with no params row (a
/// crashed create) is repaired in place and counts as a `Duplicate`.
fn resolve_by_key(
    c: &hatch_store::Connection,
    key: &str,
    payload_hash: &str,
    params_json: &str,
    ts: &str,
) -> Result<Option<CreateOutcome>> {
    let existing: Option<(String, Option<String>)> = c
        .query_row(
            "SELECT t.id, p.payload_hash FROM tasks t \
             LEFT JOIN task_run_params p ON p.task_id = t.id \
             WHERE t.idempotency_key = ?1",
            params![key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .db()?;
    let Some((id, stored_hash)) = existing else {
        return Ok(None);
    };
    match stored_hash.as_deref() {
        Some(h) if h == payload_hash => Ok(Some(CreateOutcome::Duplicate(load_in(c, &id)?))),
        None => {
            c.execute(
                "INSERT INTO task_run_params(task_id, payload_hash, params_json, created_at, updated_at) VALUES(?1,?2,?3,?4,?4)",
                params![id, payload_hash, params_json, ts],
            )
            .db()?;
            Ok(Some(CreateOutcome::Duplicate(load_in(c, &id)?)))
        }
        Some(_) => Ok(Some(CreateOutcome::Conflict { existing_id: id })),
    }
}

impl<'a> TaskStore<'a> {
    pub fn new(db: &'a Db) -> Self {
        TaskStore { db }
    }

    /// Create a task in `queued`. When `idempotency_key` is given and a
    /// task with that key already exists, the existing row is returned
    /// and no new row is created — the same key submitted twice is one
    /// task, not two. `None` (or empty) means "no dedup": always a new row.
    ///
    /// M1: the check-then-insert is a race (two concurrent submits
    /// could both miss and then collide on the UNIQUE column), so the
    /// INSERT itself is `ON CONFLICT DO NOTHING` and the caller re-reads
    /// by key — a concurrent submit returns the same row, never an error.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &self,
        kind: &str,
        title: &str,
        owner: &str,
        parent_task: &str,
        max_retries: u32,
        idempotency_key: Option<&str>,
        now: &Timestamp,
    ) -> Result<Task> {
        let key = idempotency_key.filter(|k| !k.is_empty());
        if let Some(k) = key {
            if let Some(existing) = self.get_by_key(k)? {
                return Ok(existing);
            }
        }
        let id = ids::random_id("tsk");
        let ts = to_rfc3339(now);
        self.db
            .conn()
            .execute(
                "INSERT INTO tasks(id, kind, title, owner, parent_task, status, retries, max_retries, last_heartbeat, idempotency_key, error, created_at, updated_at, finished_at) VALUES(?1,?2,?3,?4,?5,'queued',0,?6,?7,?8,'',?7,?7,NULL) ON CONFLICT(idempotency_key) DO NOTHING",
                params![id, kind, title, owner, parent_task, max_retries as i64, ts, key],
            )
            .db()?;
        if let Some(k) = key {
            if let Some(existing) = self.get_by_key(k)? {
                return Ok(existing);
            }
        }
        Ok(self.get(&id)?.expect("just-inserted task"))
    }

    /// Create a task together with its execution parameters, in one
    /// `BEGIN IMMEDIATE` transaction (P0 product closed loop): the
    /// task row and the `task_run_params` row commit or roll back
    /// together, so a crash can never leave a task without its
    /// parameters, and two concurrent submits with the same key are
    /// serialized — the loser sees the winner's row and its payload
    /// hash, and gets `Duplicate` for identical content or
    /// `Conflict` for different content (plan §7.1). Without a key
    /// this always creates (`Created`).
    ///
    /// The whole check-then-insert runs on the transaction's
    /// connection: store methods must not be called inside it (they
    /// take the same database lock and would deadlock).
    #[allow(clippy::too_many_arguments)]
    pub fn create_with_params(
        &self,
        kind: &str,
        title: &str,
        owner: &str,
        parent_task: &str,
        max_retries: u32,
        idempotency_key: Option<&str>,
        payload_hash: &str,
        params_json: &str,
        now: &Timestamp,
    ) -> Result<CreateOutcome> {
        let key = idempotency_key.filter(|k| !k.is_empty());
        let ts = to_rfc3339(now);
        self.db.transaction(|c| {
            if let Some(k) = key {
                if let Some(outcome) =
                    resolve_by_key(c, k, payload_hash, params_json, &ts)?
                {
                    return Ok(outcome);
                }
            }
            let id = ids::random_id("tsk");
            let changed = c.execute(
                "INSERT INTO tasks(id, kind, title, owner, parent_task, status, retries, max_retries, last_heartbeat, idempotency_key, error, created_at, updated_at, finished_at) VALUES(?1,?2,?3,?4,?5,'queued',0,?6,?7,?8,'',?7,?7,NULL) ON CONFLICT(idempotency_key) DO NOTHING",
                params![id, kind, title, owner, parent_task, max_retries as i64, ts, key],
            )
            .db()?;
            // The INSERT reports 0 rows only if a concurrent writer
            // slipped in between the SELECT and the INSERT — the
            // transaction already serializes writers, so this is
            // belt-and-braces. Resolve the winner the same way.
            let won = if changed == 0 {
                match key {
                    Some(k) => match resolve_by_key(c, k, payload_hash, params_json, &ts)? {
                        Some(outcome) => return Ok(outcome),
                        None => {
                            return Err(Error::Invalid(
                                "创建任务时幂等键冲突，但找不到已存在的任务".into(),
                            ));
                        }
                    },
                    None => {
                        return Err(Error::Invalid(
                            "创建任务失败：无幂等键的插入被忽略".into(),
                        ));
                    }
                }
            } else {
                id
            };
            c.execute(
                "INSERT INTO task_run_params(task_id, payload_hash, params_json, created_at, updated_at) VALUES(?1,?2,?3,?4,?4)",
                params![won, payload_hash, params_json, ts],
            )
            .db()?;
            Ok(CreateOutcome::Created(load_in(c, &won)?))
        })
    }

    /// Attach the hatch-plan plan this task runs (M1). Control plane:
    /// the owning worker records it right after creating the plan, before
    /// any step runs. Refused on a terminal task.
    pub fn set_plan_id(&self, id: &str, plan_id: &str, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        if task.status.is_terminal() {
            return Err(Error::Invalid(format!(
                "task {} 处于 {}，不能关联计划",
                id,
                task.status.as_str(),
            )));
        }
        self.db
            .conn()
            .execute(
                "UPDATE tasks SET plan_id = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, plan_id, to_rfc3339(now)],
            )
            .db()?;
        if !plan_id.is_empty() {
            // Also once the task has moved on to another plan.
            hatch_store::lineage::record(&self.db.conn(), &format!("plan:{plan_id}"), &format!("task:{id}"), now)?;
        }
        self.load(id)
    }

    /// Set the mail source (M2): `fixture` or `gmail`. Recorded once
    /// by the worker right after creation, so an approval bound to
    /// this task later executes with the right sender.
    pub fn set_source(&self, id: &str, source: &str, now: &Timestamp) -> Result<()> {
        self.db
            .conn()
            .execute(
                "UPDATE tasks SET source = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, source, to_rfc3339(now)],
            )
            .db()?;
        Ok(())
    }

    /// Record what the task runs as (see `Task::run_identity`).
    pub fn set_run_identity(&self, id: &str, identity: &str, now: &Timestamp) -> Result<()> {
        self.db
            .conn()
            .execute(
                "UPDATE tasks SET run_identity = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, identity, to_rfc3339(now)],
            )
            .db()?;
        Ok(())
    }

    /// Set the model-call budget (M1, task 3). Control plane, allowed
    /// only while the task is not running and not terminal — a running
    /// worker already read its budget at claim time.
    pub fn set_budget(&self, id: &str, max_model_calls: u64, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        if !matches!(
            task.status,
            TaskStatus::Queued | TaskStatus::Waiting | TaskStatus::Blocked
        ) {
            return Err(Error::Conflict(format!(
                "task {} 处于 {}，不能设置预算（仅排队/等待/阻塞时可设）",
                id,
                task.status.as_str(),
            )));
        }
        self.db
            .conn()
            .execute(
                "UPDATE tasks SET max_model_calls = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, max_model_calls as i64, to_rfc3339(now)],
            )
            .db()?;
        self.load(id)
    }

    /// Set the model-call budget while holding the task's lease (M1):
    /// the worker that claimed the task may raise the budget it was
    /// resumed with (e.g. `task run --max-model-calls N --task X`).
    /// A concurrent worker with a different lease cannot change it.
    pub fn set_budget_leased(
        &self,
        id: &str,
        lease: &Lease,
        max_model_calls: u64,
        now: &Timestamp,
    ) -> Result<Task> {
        let task = self.load(id)?;
        if task.status != TaskStatus::Running {
            return Err(Error::Invalid(format!(
                "task {} 处于 {}，不能设置预算（仅执行中可由持有租约的 worker 设置）",
                id,
                task.status.as_str(),
            )));
        }
        let changed = self
            .db
            .conn()
            .execute(
                "UPDATE tasks SET max_model_calls = ?2, updated_at = ?3 WHERE id = ?1 AND status = 'running' AND lease_owner = ?4 AND lease_generation = ?5",
                params![
                    id,
                    max_model_calls as i64,
                    to_rfc3339(now),
                    lease.owner,
                    lease.generation as i64
                ],
            )
            .db()?;
        if changed == 0 {
            return Err(Error::Invalid(format!(
                "task {id} 的租约已失效或已被他人接管，不能设置预算"
            )));
        }
        self.load(id)
    }

    /// §10.2: move the task's plan to the next version, but only when
    /// the caller expected the current one — one conditional UPDATE, so
    /// two commands racing on the same expected version cannot both
    /// win. The loser gets `Err` naming the current version.
    pub fn bump_plan_version(&self, id: &str, expected: u64, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        if task.status.is_terminal() {
            return Err(Error::Conflict(format!(
                "task {} 处于 {}，不能变更计划",
                id,
                task.status.as_str(),
            )));
        }
        let changed = self
            .db
            .conn()
            .execute(
                "UPDATE tasks SET plan_version = plan_version + 1, updated_at = ?2 WHERE id = ?1 AND plan_version = ?3",
                params![id, to_rfc3339(now), expected as i64],
            )
            .db()?;
        if changed == 0 {
            return Err(Error::Conflict(format!(
                "task {} 的计划版本已是 v{}，不是期望的 v{}（版本已推进，指令过期）",
                id,
                task.plan_version,
                expected,
            )));
        }
        self.load(id)
    }

    pub fn get(&self, id: &str) -> Result<Option<Task>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!("SELECT {COLS} FROM tasks WHERE id = ?1"))
            .db()?;
        st.query_row(params![id], row).optional().db()
    }

    /// The task that runs plan `plan_id`, if any (the newest, should
    /// several name it).
    pub fn by_plan(&self, plan_id: &str) -> Result<Option<Task>> {
        if plan_id.is_empty() {
            return Ok(None);
        }
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {COLS} FROM tasks WHERE plan_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1"
            ))
            .db()?;
        st.query_row(params![plan_id], row).optional().db()
    }

    pub fn get_by_key(&self, key: &str) -> Result<Option<Task>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {COLS} FROM tasks WHERE idempotency_key = ?1"
            ))
            .db()?;
        st.query_row(params![key], row).optional().db()
    }

    /// All tasks, optionally filtered by status, newest first.
    pub fn list(&self, status: Option<TaskStatus>, limit: usize) -> Result<Vec<Task>> {
        let conn = self.db.conn();
        let mut st = match status {
            Some(_) => conn
                .prepare(&format!(
                    "SELECT {COLS} FROM tasks WHERE status = ?1 ORDER BY created_at DESC LIMIT ?2"
                ))
                .db()?,
            None => conn
                .prepare(&format!(
                    "SELECT {COLS} FROM tasks ORDER BY created_at DESC LIMIT ?1"
                ))
                .db()?,
        };
        let rows = match status {
            Some(s) => st.query_map(params![s.as_str(), limit as i64], row).db()?,
            None => st.query_map(params![limit as i64], row).db()?,
        };
        rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>().db()
    }

    /// Tasks that are not done: the set reconcile looks at.
    pub fn open(&self) -> Result<Vec<Task>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {COLS} FROM tasks WHERE status NOT IN ('done','failed','cancelled') ORDER BY created_at"
            ))
            .db()?;
        let rows = st.query_map([], row).db()?;
        rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>().db()
    }

    /// Children of one task, oldest first.
    pub fn children(&self, parent_task: &str) -> Result<Vec<Task>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!(
                "SELECT {COLS} FROM tasks WHERE parent_task = ?1 ORDER BY created_at"
            ))
            .db()?;
        let rows = st.query_map(params![parent_task], row).db()?;
        rows.collect::<hatch_store::rusqlite::Result<Vec<_>>>().db()
    }

    /// Enforce the exact source state for one transition. The generic
    /// table ([`TaskStatus::can_transition_to`]) cannot tell `start` from
    /// `retry` from `unblock` — all three land in `running` — so each
    /// method names its own source state here.
    fn must_be(&self, task: &Task, allowed: &[TaskStatus], action: &str) -> Result<()> {
        if !allowed.contains(&task.status) {
            return Err(Error::Conflict(format!(
                "task {} 处于 {}，不能{action}",
                task.id,
                task.status.as_str(),
            )));
        }
        Ok(())
    }

    fn load(&self, id: &str) -> Result<Task> {
        self.get(id)?
            .ok_or_else(|| Error::NotFound(format!("task {id} 不存在")))
    }

    /// The atomic claim: one UPDATE conditioned on the expected source
    /// status, issuing a fresh lease (generation + 1, expiry = now +
    /// `ttl_secs`). Two workers racing to claim the same task cannot
    /// both win — the loser's UPDATE matches zero rows and this returns
    /// `Err`. `bump_retries` is true only for `retry` (a restart after
    /// waiting, which is what the retry budget counts). `blocked_kind`
    /// is `Some` only for `unblock`, which clears the blocking reason in
    /// the same UPDATE (one write, never a half-cleared row).
    /// The seven parameters are the claim's dimensions (identity,
    /// source state, lease, retry/boundary flags); a parameter struct
    /// would churn every transition caller for no gain.
    #[allow(clippy::too_many_arguments)]
    fn claim(
        &self,
        id: &str,
        from: TaskStatus,
        owner: &str,
        ttl_secs: u64,
        bump_retries: bool,
        blocked_kind: Option<BlockedKind>,
        now: &Timestamp,
    ) -> Result<Task> {
        let ts = to_rfc3339(now);
        let expires = to_rfc3339(&(*now + Duration::seconds(ttl_secs as i64)));
        let retries_sql = if bump_retries {
            ", retries = retries + 1"
        } else {
            ""
        };
        // Safe to splice: `as_str` is a fixed vocabulary string, never
        // user input (see `BlockedKind`).
        let blocked_sql = match blocked_kind {
            Some(k) => format!(", blocked_kind = '{}'", k.as_str()),
            None => String::new(),
        };
        let changed = self
            .db
            .conn()
            .execute(
                &format!(
                    "UPDATE tasks SET status = 'running', lease_owner = ?2, lease_generation = lease_generation + 1, lease_ttl_secs = ?3, lease_expires_at = ?4, last_heartbeat = ?5, updated_at = ?5{retries_sql}{blocked_sql} WHERE id = ?1 AND status = ?6"
                ),
                params![id, owner, ttl_secs as i64, expires, ts, from.as_str()],
            )
            .db()?;
        if changed == 0 {
            let task = self.load(id)?;
            return Err(Error::Invalid(format!(
                "task {} 处于 {}，不能认领（需要 {}；可能已被其他 worker 认领）",
                task.id,
                task.status.as_str(),
                from.as_str(),
            )));
        }
        self.load(id)
    }

    /// A guarded status move out of `running`: the UPDATE is conditioned
    /// on the caller's lease (owner + generation) as well as the status,
    /// so a stale owner — one superseded by `reclaim` after its lease
    /// expired — matches zero rows and gets `Err` instead of overwriting
    /// its successor. `lease = None` is the control-plane path (reconcile,
    /// user cancel): no lease to check, the load + `must_be` above is the
    /// only guard, which is enough because those callers are single-owner
    /// by construction. `blocked_kind` is `Some` only for `block`, which
    /// records the reason in the same UPDATE.
    fn transition(
        &self,
        id: &str,
        to: TaskStatus,
        lease: Option<&Lease>,
        blocked_kind: Option<BlockedKind>,
        error: &str,
        now: &Timestamp,
    ) -> Result<Task> {
        let finished = if to.is_terminal() {
            Some(to_rfc3339(now))
        } else {
            None
        };
        let ts = to_rfc3339(now);
        // Safe to splice: `as_str` is a fixed vocabulary string, never
        // user input (see `BlockedKind`).
        let blocked_sql = match blocked_kind {
            Some(k) => format!(", blocked_kind = '{}'", k.as_str()),
            None => String::new(),
        };
        let changed = match lease {
            Some(l) => self
                .db
                .conn()
                .execute(
                    &format!(
                        "UPDATE tasks SET status = ?2, error = ?3, updated_at = ?4, finished_at = COALESCE(?5, finished_at){blocked_sql} WHERE id = ?1 AND status = 'running' AND lease_owner = ?6 AND lease_generation = ?7"
                    ),
                    params![id, to.as_str(), error, ts, finished, l.owner, l.generation as i64],
                )
                .db()?,
            None => self
                .db
                .conn()
                .execute(
                    &format!(
                        "UPDATE tasks SET status = ?2, error = ?3, updated_at = ?4, finished_at = COALESCE(?5, finished_at){blocked_sql} WHERE id = ?1"
                    ),
                    params![id, to.as_str(), error, ts, finished],
                )
                .db()?,
        };
        if changed == 0 {
            let task = self.load(id)?;
            return Err(Error::Conflict(format!(
                "task {} 处于 {}，租约已失效或已被他人接管，不能转为 {}",
                task.id,
                task.status.as_str(),
                to.as_str(),
            )));
        }
        self.load(id)
    }

    /// queued → running. Issues a fresh lease for `owner` (TTL
    /// `ttl_secs`); does not bump `retries` (first start, not a retry).
    /// Atomic: a second worker claiming the same task gets `Err`.
    pub fn start(&self, id: &str, owner: &str, ttl_secs: u64, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        self.must_be(&task, &[TaskStatus::Queued], "开始")?;
        self.claim(id, TaskStatus::Queued, owner, ttl_secs, false, None, now)
    }

    /// running → waiting. The system will pick it up again (via `retry`).
    /// The caller must hold the lease (`Some`); reconcile passes `None`.
    pub fn wait(
        &self,
        id: &str,
        lease: Option<&Lease>,
        note: &str,
        now: &Timestamp,
    ) -> Result<Task> {
        let task = self.load(id)?;
        self.must_be(&task, &[TaskStatus::Running], "挂起等待")?;
        self.transition(id, TaskStatus::Waiting, lease, None, note, now)
    }

    /// running → blocked: waiting on something external. Records the
    /// structured reason (`blocked_kind`) as well as the note, so the
    /// task list can show *why* it waits without parsing free text.
    /// Reconcile never moves it back.
    pub fn block(
        &self,
        id: &str,
        lease: Option<&Lease>,
        kind: BlockedKind,
        reason: &str,
        now: &Timestamp,
    ) -> Result<Task> {
        let task = self.load(id)?;
        self.must_be(&task, &[TaskStatus::Running], "阻塞")?;
        self.transition(id, TaskStatus::Blocked, lease, Some(kind), reason, now)
    }

    /// blocked → running: the thing it waited on has arrived. Issues a
    /// fresh lease (the old one died with the block) and clears
    /// `blocked_kind` in the same UPDATE.
    pub fn unblock(&self, id: &str, owner: &str, ttl_secs: u64, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        self.must_be(&task, &[TaskStatus::Blocked], "解除阻塞")?;
        self.claim(
            id,
            TaskStatus::Blocked,
            owner,
            ttl_secs,
            false,
            Some(BlockedKind::None),
            now,
        )
    }

    /// waiting → running. Issues a fresh lease and bumps `retries`: this
    /// is a restart after waiting, which is what the retry budget counts.
    pub fn retry(&self, id: &str, owner: &str, ttl_secs: u64, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        self.must_be(&task, &[TaskStatus::Waiting], "重试")?;
        self.claim(id, TaskStatus::Waiting, owner, ttl_secs, true, None, now)
    }

    /// running → done. The caller must hold the lease (`Some`); a stale
    /// owner gets `Err` and writes nothing.
    pub fn finish(&self, id: &str, lease: Option<&Lease>, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        self.must_be(&task, &[TaskStatus::Running], "完成")?;
        self.transition(id, TaskStatus::Done, lease, None, "", now)
    }

    /// queued / running / waiting / blocked → failed. Terminal, with the
    /// reason recorded and `finished_at` set. A running task needs the
    /// lease (`Some`); reconcile passes `None`.
    pub fn fail(
        &self,
        id: &str,
        lease: Option<&Lease>,
        error: &str,
        now: &Timestamp,
    ) -> Result<Task> {
        let task = self.load(id)?;
        self.must_be(
            &task,
            &[
                TaskStatus::Queued,
                TaskStatus::Running,
                TaskStatus::Waiting,
                TaskStatus::Blocked,
            ],
            "标记失败",
        )?;
        let done = self.transition(id, TaskStatus::Failed, lease, None, error, now)?;
        let _ = self
            .db
            .audit("task", "task_failed", &format!("{}: {error}", task.id));
        Ok(done)
    }

    /// queued / running / waiting / blocked → cancelled (user cancel,
    /// §7.2). Terminal. A control-plane write: it needs no lease —
    /// cancelling is the user's decision, not the worker's — and a
    /// worker that notices it stops claiming new steps and lets
    /// in-flight calls reconcile against the ledger. The worker
    /// propagation (stop claiming, keep reconciling) is M1 work.
    pub fn cancel(&self, id: &str, note: &str, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        self.must_be(
            &task,
            &[
                TaskStatus::Queued,
                TaskStatus::Running,
                TaskStatus::Waiting,
                TaskStatus::Blocked,
            ],
            "取消",
        )?;
        self.transition(id, TaskStatus::Cancelled, None, None, note, now)
    }

    /// queued / running / waiting → blocked (kind `paused`, task 5).
    /// A user hold, not a terminal state: the worker stops claiming new
    /// steps at the next step boundary, and a later `task run --task`
    /// resumes from the breakpoint via `unblock`, which clears the kind.
    /// A blocked task (e.g. waiting on approval) cannot be paused — it
    /// claims no steps anyway. Control-plane: no lease, same as
    /// `cancel`. Reconcile never moves a blocked task, so a paused task
    /// stays paused until the user resumes it.
    pub fn pause(&self, id: &str, note: &str, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        self.must_be(
            &task,
            &[TaskStatus::Queued, TaskStatus::Running, TaskStatus::Waiting],
            "暂停",
        )?;
        self.transition(
            id,
            TaskStatus::Blocked,
            None,
            Some(BlockedKind::Paused),
            note,
            now,
        )
    }

    /// blocked(paused) → queued (P0 product closed loop): the user
    /// resumes a paused task, so the resident worker may claim it
    /// again via `start`. A task held for a model or for a driver
    /// confirmation (T02), or one that stopped for a human
    /// (`missing_info`), resumes the same way: the user says it was
    /// dealt with. Nothing else does — a
    /// task blocked on an approval waits for the approval, not for
    /// a resume, and claiming it early would just re-request the
    /// same approval. Refused otherwise (including terminal tasks).
    pub fn resume(&self, id: &str, note: &str, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        let resumable = matches!(
            task.blocked_kind,
            BlockedKind::Paused
                | BlockedKind::Model
                | BlockedKind::Confirm
                | BlockedKind::Connection
                | BlockedKind::MissingInfo
        );
        if task.status != TaskStatus::Blocked || !resumable {
            return Err(Error::Conflict(format!(
                "task {} 处于 {}（{}），不能恢复（只有用户暂停、等待模型、等待连接、等待确认或等待人工处理的任务可以恢复）",
                task.id,
                task.status.as_str(),
                task.blocked_kind.as_str(),
            )));
        }
        self.transition(
            id,
            TaskStatus::Queued,
            None,
            Some(BlockedKind::None),
            note,
            now,
        )
    }

    /// waiting → queued with a larger model-call budget: the user lets a
    /// task that spent its budget go on. Control plane, no lease.
    pub fn requeue_with_budget(
        &self,
        id: &str,
        max_model_calls: u64,
        note: &str,
        now: &Timestamp,
    ) -> Result<Task> {
        self.db.transaction(|_| {
            let task = self.load(id)?;
            self.must_be(&task, &[TaskStatus::Waiting], "提高预算")?;
            self.set_budget(id, max_model_calls, now)?;
            self.transition(id, TaskStatus::Queued, None, None, note, now)
        })
    }

    /// Refresh the heartbeat of a running task: proof its owner is alive,
    /// and extend the lease expiry by the stored TTL. Only the lease
    /// holder may heartbeat — a stale owner gets `Err`. Expiry alone
    /// does not invalidate the owner (only `reclaim` can change hands),
    /// so a heartbeat that arrives just after the expiry still counts.
    /// Only `running` tasks heartbeat; a queued task never started and a
    /// waiting / blocked one is paused by design. D7 owns live heartbeat
    /// updates and liveness probing; D6 only stores the field.
    /// A beat never moves the clock back: a runner that beats with the
    /// time it was claimed at must not undo a fresher beat (the
    /// timestamps are fixed-width, so MAX is the later one).
    pub fn heartbeat(&self, id: &str, lease: &Lease, now: &Timestamp) -> Result<Task> {
        let task = self.load(id)?;
        if task.status != TaskStatus::Running {
            return Err(Error::Invalid(format!(
                "task {} 处于 {}，不能心跳（只有执行中的任务心跳）",
                task.id,
                task.status.as_str()
            )));
        }
        let expires = to_rfc3339(&(*now + Duration::seconds(task.lease_ttl_secs as i64)));
        let changed = self
            .db
            .conn()
            .execute(
                "UPDATE tasks SET last_heartbeat = MAX(last_heartbeat, ?2), lease_expires_at = MAX(lease_expires_at, ?3), updated_at = MAX(updated_at, ?2) WHERE id = ?1 AND status = 'running' AND lease_owner = ?4 AND lease_generation = ?5",
                params![id, to_rfc3339(now), expires, lease.owner, lease.generation as i64],
            )
            .db()?;
        if changed == 0 {
            return Err(Error::Invalid(format!(
                "task {id} 的租约已失效或已被他人接管，不能心跳",
            )));
        }
        self.load(id)
    }

    /// Take over a `running` task whose lease expired: issues a fresh
    /// lease (generation + 1) to `owner`. The expiry is compared as an
    /// RFC3339 string — `to_rfc3339` is fixed-width (`...T...Z`), so
    /// lexicographic order is chronological order. Fails while the lease
    /// is still valid, so a live owner can never be stolen from.
    pub fn reclaim(&self, id: &str, owner: &str, ttl_secs: u64, now: &Timestamp) -> Result<Task> {
        let ts = to_rfc3339(now);
        let expires = to_rfc3339(&(*now + Duration::seconds(ttl_secs as i64)));
        let changed = self
            .db
            .conn()
            .execute(
                "UPDATE tasks SET lease_owner = ?2, lease_generation = lease_generation + 1, lease_ttl_secs = ?3, lease_expires_at = ?4, last_heartbeat = ?5, updated_at = ?5 WHERE id = ?1 AND status = 'running' AND lease_expires_at <> '' AND lease_expires_at < ?5",
                params![id, owner, ttl_secs as i64, expires, ts],
            )
            .db()?;
        if changed == 0 {
            let task = self.load(id)?;
            return Err(Error::Invalid(format!(
                "task {} 处于 {}，租约未过期，不能接管",
                task.id,
                task.status.as_str(),
            )));
        }
        self.load(id)
    }

    /// Converge tasks a previous process left in `running` (see module
    /// docs for the rules). Returns what it did; `Ok` with zero counts
    /// is the common case (nothing stale). Best-effort per task: one bad
    /// row never stops the rest.
    pub fn reconcile(&self, now: &Timestamp, stale_after_secs: u64) -> Result<ReconcileReport> {
        let mut report = ReconcileReport::default();
        for task in self.open()? {
            if task.status != TaskStatus::Running {
                continue;
            }
            report.examined += 1;
            let stale = match parse_rfc3339(&task.last_heartbeat) {
                Ok(t) => now.signed_duration_since(t).num_seconds() >= stale_after_secs as i64,
                Err(_) => true,
            };
            if !stale {
                continue;
            }
            if task.retries < task.max_retries {
                let note = format!(
                    "心跳过期（上次心跳 {}），进程可能已崩溃；放回等待重试",
                    task.last_heartbeat
                );
                if self.wait(&task.id, None, &note, now).is_ok() {
                    report.revived += 1;
                    let _ = self.db.audit(
                        "task",
                        "task_reconciled",
                        &format!("{}: 运行中记录已放回等待", task.id),
                    );
                }
            } else {
                let note = format!(
                    "心跳过期（上次心跳 {}）且重试次数已用完（{}/{}）",
                    task.last_heartbeat, task.retries, task.max_retries
                );
                if self.fail(&task.id, None, &note, now).is_ok() {
                    report.failed += 1;
                    let _ = self.db.audit(
                        "task",
                        "task_reconciled",
                        &format!("{}: 运行中记录已标记失败", task.id),
                    );
                }
            }
        }
        Ok(report)
    }
}

#[cfg(test)]
#[path = "../tests/unit/store.rs"]
mod tests;
