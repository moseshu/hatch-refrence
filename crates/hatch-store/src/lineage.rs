//! T09a: which conversation a derived origin acts for.
//!
//! A task filed from a chat, the plan it runs, a scheduled job's run and a
//! sub-agent each act under an origin of their own (see
//! `hatch_core::ids`). What one of them left open concerns the others all
//! the same, so each is traced back to where the work was asked for. That is
//! read from what the runtime recorded when it started the work, never from
//! what a model says: an entry of `origin_sources`, or else the record the
//! work itself has (its task, plan, job or run).

use crate::{DbResultExt, OptionalExtension};
use hatch_core::ids::{conversation_origins, RUN_MARK};
use hatch_core::time::{to_rfc3339, Timestamp};
use hatch_core::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;

/// Work may be derived from derived work, but not endlessly.
const DEPTH: usize = 64;

/// The one name for `origin` here: any entry of a conversation is its first
/// one, and a plan's version or a task's step is the plan or the task.
fn node(origin: &str) -> String {
    for prefix in ["plan:", "task:"] {
        if let Some(rest) = origin.strip_prefix(prefix) {
            return format!("{prefix}{}", rest.split(':').next().unwrap_or(rest));
        }
    }
    conversation_origins(origin).into_iter().next().unwrap_or_default()
}

/// Whether `a` and `b` name the same work: entries of one conversation, or
/// versions of one plan, whatever they act for.
pub fn same_work(a: &str, b: &str) -> bool {
    node(a) == node(b)
}

/// Record that `origin` acts for `source`. Naming another source than the
/// one on record, one that acts for another conversation or for nobody
/// known, leaves the origin disputed, and [`root`] unknown: neither is taken
/// over the other.
pub fn record(c: &Connection, origin: &str, source: &str, now: &Timestamp) -> Result<()> {
    let (origin, source) = (node(origin), node(source));
    if origin.is_empty() || source.is_empty() {
        return Ok(());
    }
    let added = c
        .execute(
            "INSERT INTO origin_sources(origin, source, disputed, created_at) VALUES(?1, ?2, 0, ?3) \
             ON CONFLICT(origin) DO NOTHING",
            params![origin, source, to_rfc3339(now)],
        )
        .db()?;
    if added > 0 {
        return Ok(());
    }
    let Some((prior, disputed)) = recorded(c, &origin)? else {
        return Ok(());
    };
    if disputed || prior == source {
        return Ok(());
    }
    if prior == origin {
        // Known only as itself until now.
        c.execute("UPDATE origin_sources SET source = ?2 WHERE origin = ?1", params![origin, source]).db()?;
        return Ok(());
    }
    let asked_by = root(c, &prior)?;
    if asked_by.is_none() || asked_by != root(c, &source)? {
        c.execute("UPDATE origin_sources SET disputed = 1 WHERE origin = ?1", params![origin]).db()?;
    }
    Ok(())
}

/// The source on record for `origin`, and whether it is disputed.
fn recorded(c: &Connection, origin: &str) -> Result<Option<(String, bool)>> {
    c.query_row("SELECT source, disputed FROM origin_sources WHERE origin = ?1", params![origin], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
    .optional()
    .db()
}

/// Where the work of `origin` was asked for: the same name for every origin
/// that acts for one conversation. `None` when that cannot be told, because
/// nothing records it or the records disagree.
pub fn root(c: &Connection, origin: &str) -> Result<Option<String>> {
    root_of(c, &node(origin), DEPTH, &mut HashMap::new())
}

/// `known` holds what was found for each origin met so far; `None` for one
/// still being traced, so a circle leads nowhere.
fn root_of(
    c: &Connection,
    at: &str,
    depth: usize,
    known: &mut HashMap<String, Option<String>>,
) -> Result<Option<String>> {
    if at.is_empty() || depth == 0 {
        return Ok(None);
    }
    if let Some(root) = known.get(at) {
        return Ok(root.clone());
    }
    known.insert(at.to_string(), None);
    let mut sources = Vec::new();
    match recorded(c, at)? {
        Some((_, true)) => return Ok(None),
        Some((source, false)) => sources.push(source),
        None => {}
    }
    // A plan may serve several tasks, and take on another one after its
    // source was recorded. They all have to agree.
    if let Some(plan) = at.strip_prefix("plan:") {
        sources.extend(all(c, "SELECT 'task:' || id FROM tasks WHERE plan_id = ?1", plan)?);
    }
    if sources.is_empty() {
        match own_record(c, at)? {
            Some(source) => sources.push(source),
            None => return Ok(None),
        }
    }
    sources.sort();
    sources.dedup();
    if sources.len() > 1 {
        // That it is known as itself says nothing against the others.
        sources.retain(|source| source != at);
    }
    let mut roots = Vec::new();
    for source in &sources {
        let root = if source == at { Some(at.to_string()) } else { root_of(c, source, depth - 1, known)? };
        match root {
            Some(root) => roots.push(root),
            None => return Ok(None),
        }
    }
    roots.dedup();
    let found = if roots.len() == 1 { roots.pop() } else { None };
    known.insert(at.to_string(), found.clone());
    Ok(found)
}

/// Every value of the one-column query `sql` for `arg`.
fn all(c: &Connection, sql: &str, arg: &str) -> Result<Vec<String>> {
    let mut st = c.prepare(sql).db()?;
    let rows = st.query_map(params![arg], |r| r.get(0)).db()?;
    rows.collect::<rusqlite::Result<Vec<_>>>().db()
}

/// What the record of the work itself says about `at`: what it acts for,
/// `at` when it acts for nothing else, `None` when it is work that must have
/// a record and has none.
fn own_record(c: &Connection, at: &str) -> Result<Option<String>> {
    let one = |sql: &str, arg: &str| -> Result<Option<String>> {
        c.query_row(sql, params![arg], |r| r.get(0)).optional().db()
    };
    if let Some(plan) = at.strip_prefix("plan:") {
        return one("SELECT 'plan:' || id FROM plans WHERE id = ?1", plan);
    }
    if let Some(task) = at.strip_prefix("task:") {
        return one(
            "SELECT 'task:' || CASE WHEN parent_task = '' THEN id ELSE parent_task END FROM tasks WHERE id = ?1",
            task,
        );
    }
    if let Some(run) = at.strip_prefix("subagent:") {
        return Ok(one("SELECT parent FROM subagent_runs WHERE id = ?1", run)?.map(|parent| {
            parent
                .strip_prefix("session:")
                .map_or_else(|| parent.clone(), |session| format!("chat:{session}"))
        }));
    }
    if at.starts_with("scheduled:") {
        // By the run, which names its job by id. A name is no proof: another
        // job may have taken it since.
        let Some((job, run)) = at.split_once(RUN_MARK) else {
            return Ok(None);
        };
        let jobs = all(c, "SELECT DISTINCT job_id FROM job_runs WHERE operation = ?1 OR id = ?1", run)?;
        let [id] = jobs.as_slice() else {
            return Ok(None);
        };
        // Known under another name, it is not the job the origin tells of.
        let name = one("SELECT 'scheduled:' || name FROM jobs WHERE id = ?1", id)?;
        return Ok(name.is_none_or(|name| name == job).then(|| format!("job:{id}")));
    }
    Ok(Some(at.to_string()))
}

/// Keep the conversation the attempted write `approval` of `origin` is made
/// for, as far as it can be told now.
pub fn record_write(c: &Connection, approval: &str, origin: &str) -> Result<()> {
    let source = root(c, origin)?.unwrap_or_default();
    c.execute("INSERT OR REPLACE INTO write_sources(approval_id, source) VALUES(?1, ?2)", params![approval, source])
        .db()?;
    Ok(())
}

/// The conversation kept for `approval`; `None` when there is none.
pub fn write_source(c: &Connection, approval: &str) -> Result<Option<String>> {
    c.query_row("SELECT source FROM write_sources WHERE approval_id = ?1 AND source <> ''", params![approval], |r| {
        r.get(0)
    })
    .optional()
    .db()
}

/// Keep it for the writes attempted before that was done, as things stand
/// now. Rows already there are kept.
pub(crate) fn record_old_writes(c: &Connection) -> Result<()> {
    let attempted: Vec<(String, String)> = {
        let mut st = c
            .prepare(
                "SELECT a.id, a.origin FROM approvals a WHERE (a.status = 'needs_review' OR EXISTS \
                 (SELECT 1 FROM action_ledger l WHERE l.idempotency_key = a.idempotency_key)) \
                 AND NOT EXISTS (SELECT 1 FROM write_sources s WHERE s.approval_id = a.id)",
            )
            .db()?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).db()?;
        rows.collect::<rusqlite::Result<Vec<_>>>().db()?
    };
    for (approval, origin) in attempted {
        record_write(c, &approval, &origin)?;
    }
    Ok(())
}

/// v37: what a database from before `origin_sources` still tells about work
/// asked for in a conversation. Rows already there are kept.
pub(crate) fn record_old(c: &Connection) -> Result<()> {
    c.execute_batch(
        // A job approved in a conversation, found by the id in its receipt.
        "INSERT OR IGNORE INTO origin_sources(origin, source, disputed, created_at) \
         SELECT 'job:' || j.id, CASE \
             WHEN substr(a.origin, 1, 4) = 'api:' THEN 'chat:' || substr(a.origin, 5) \
             WHEN substr(a.origin, 1, 5) = 'wake:' THEN 'chat:' || substr(a.origin, 6) \
             ELSE a.origin END, 0, j.created_at \
         FROM jobs j JOIN action_ledger l ON l.kind = 'create_job' AND instr(l.result, j.id) > 0 \
         JOIN approvals a ON a.idempotency_key = l.idempotency_key; \
         INSERT OR IGNORE INTO origin_sources(origin, source, disputed, created_at) \
         SELECT 'scheduled:' || j.name || '#run:' || r.operation, 'job:' || j.id, 0, r.started_at \
         FROM job_runs r JOIN jobs j ON j.id = r.job_id WHERE r.operation <> ''; \
         INSERT OR IGNORE INTO origin_sources(origin, source, disputed, created_at) \
         SELECT 'chat:' || conversation, 'job:' || job_id, 0, '' FROM job_conversations; \
         INSERT OR IGNORE INTO origin_sources(origin, source, disputed, created_at) \
         SELECT 'chat:' || s.id, 'task:' || t.id, 0, t.created_at \
         FROM sessions s JOIN tasks t ON s.title = 'task:' || t.id;",
    )
    .db()
}
