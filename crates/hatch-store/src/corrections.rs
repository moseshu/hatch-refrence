//! v36: which operation an old approval was another attempt at. Before
//! `approval_corrections` this was told only by idempotency keys.

use crate::{DbResultExt, OptionalExtension};
use hatch_core::ids::{conversation_origins, same_conversation};
use hatch_core::Result;
use rusqlite::{params, Connection};

/// How the note of an approval begins that the user found never took
/// effect (`RECONCILED_NOT_APPLIED` in hatch-policy).
const NOT_APPLIED: &str = "用户对账：未生效";

/// Record what the keys still tell, then name every operation by its first
/// attempt, whichever entries of the conversation it came through. Rows already there are kept, and their roots corrected.
pub(crate) fn record_old(c: &Connection) -> Result<()> {
    // `{first}#retry-…` corrected `first`. The one it named, if that was a
    // correction itself, is not told apart from the first.
    c.execute(
        "INSERT OR IGNORE INTO approval_corrections(approval_id, corrects_id, root_id, created_at) \
         SELECT r.id, a.id, a.id, r.created_at FROM approvals r JOIN approvals a \
         ON a.idempotency_key = substr(r.idempotency_key, 1, instr(r.idempotency_key, '#retry-') - 1) \
         WHERE instr(r.idempotency_key, '#retry-') > 0",
        [],
    )
    .db()?;
    record_repeats(c)?;
    settle_roots(c)?;
    join_entries(c)
}

/// `{key}#rev-{n}` proposed the action of `key` again. When an earlier one
/// was attempted and found not to have taken effect, it is that operation
/// again; when it was only superseded, it is not.
fn record_repeats(c: &Connection) -> Result<()> {
    let repeats = {
        let mut st = c
            .prepare(
                "SELECT id, idempotency_key, created_at FROM approvals \
                 WHERE instr(idempotency_key, '#rev-') > 0",
            )
            .db()?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
            .db()?;
        rows.collect::<rusqlite::Result<Vec<_>>>().db()?
    };
    for (id, key, created_at) in repeats {
        let Some((base, Ok(n))) = key.rsplit_once("#rev-").map(|(base, n)| (base, n.parse::<u32>())) else {
            continue;
        };
        for n in (1..n).rev() {
            let earlier = if n == 1 { base.to_string() } else { format!("{base}#rev-{n}") };
            let found: Option<(String, bool)> = c
                .query_row(
                    "SELECT id, status = 'failed' AND substr(note, 1, length(?2)) = ?2 \
                     FROM approvals WHERE idempotency_key = ?1",
                    params![earlier, NOT_APPLIED],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .db()?;
            match found {
                Some((attempt, true)) => {
                    c.execute(
                        "INSERT OR IGNORE INTO approval_corrections(approval_id, corrects_id, root_id, created_at) \
                         VALUES(?1, ?2, ?2, ?3)",
                        params![id, attempt, created_at],
                    )
                    .db()?;
                    break;
                }
                Some(_) => {}
                // Keys are used in order: a gap means the number is not ours.
                None => break,
            }
        }
    }
    Ok(())
}

/// The root of an operation is its first attempt in that attempt's first
/// version. A root found above may be a revised version, or itself an
/// attempt at an earlier operation; follow both until nothing changes. Each
/// step leads to an older approval; the bound guards against a corrupted
/// table.
fn settle_roots(c: &Connection) -> Result<()> {
    for _ in 0..10_000 {
        let revised = c
            .execute(
                "UPDATE approval_corrections SET root_id = \
                   (SELECT v.operation_id FROM approval_revisions v WHERE v.approval_id = root_id) \
                 WHERE EXISTS(SELECT 1 FROM approval_revisions v \
                   WHERE v.approval_id = root_id AND v.operation_id <> root_id)",
                [],
            )
            .db()?;
        let corrected = c
            .execute(
                "UPDATE approval_corrections SET root_id = \
                   (SELECT p.root_id FROM approval_corrections p \
                    WHERE p.approval_id = approval_corrections.root_id) \
                 WHERE EXISTS(SELECT 1 FROM approval_corrections p \
                   WHERE p.approval_id = approval_corrections.root_id \
                     AND p.root_id <> approval_corrections.root_id)",
                [],
            )
            .db()?;
        if revised + corrected == 0 {
            break;
        }
    }
    Ok(())
}

/// Before v36 each entry of a conversation (command line, API, wake-up)
/// that repeated an action got a chain of keys of its own,
/// `{action}#origin:{entry}`, beside the one that held `{action}` first.
/// Now one of them stands for the whole conversation, so all are made one
/// operation, and what any of them left open holds the next attempt.
/// Declared separate operations (`#op:`) and plan steps (`#step:`) have
/// keys of their own and are left alone, and so are other conversations.
/// Roots must be settled, and stay so.
fn join_entries(c: &Connection) -> Result<()> {
    let scoped: Vec<(String, String)> = {
        let mut st = c
            .prepare(
                "SELECT idempotency_key, origin FROM approvals \
                 WHERE instr(idempotency_key, '#origin:') > 0 ORDER BY created_at, id",
            )
            .db()?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).db()?;
        rows.collect::<rusqlite::Result<_>>().db()?
    };
    for (key, origin) in scoped {
        let entries = conversation_origins(&origin);
        // The first key of a chain leads to the rest of it.
        let Some(action) = entries.iter().find_map(|entry| key.strip_suffix(&format!("#origin:{entry}"))) else {
            continue;
        };
        let mut chains = vec![chain(c, action, &origin)?];
        for entry in &entries {
            chains.push(chain(c, &format!("{action}#origin:{entry}"), &origin)?);
        }
        chains.retain(|chain| !chain.is_empty());
        // A single chain already tells its own story.
        if chains.len() < 2 {
            continue;
        }
        let found = chains.concat();
        for id in found.iter().skip(1) {
            join(c, &found[0], id)?;
        }
    }
    Ok(())
}

/// The approvals on `key` and its revision keys, in order, while they are
/// the conversation's of `origin`.
fn chain(c: &Connection, key: &str, origin: &str) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for n in 1u32.. {
        let next = if n == 1 { key.to_string() } else { format!("{key}#rev-{n}") };
        let row: Option<(String, String)> = c
            .query_row(
                "SELECT id, origin FROM approvals WHERE idempotency_key = ?1",
                params![next],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .db()?;
        match row {
            Some((id, of)) if same_conversation(&of, origin) => found.push(id),
            _ => break,
        }
    }
    Ok(found)
}

/// Make the operations of the approvals `a` and `b` one, under the older
/// root. A root is no attempt at anything earlier, so it has no row yet.
fn join(c: &Connection, a: &str, b: &str) -> Result<()> {
    let root = |id: &str| -> Result<(String, String)> {
        c.query_row(
            "WITH first(id) AS (SELECT COALESCE( \
               (SELECT operation_id FROM approval_revisions WHERE approval_id = ?1), ?1)), \
             root(id) AS (SELECT COALESCE( \
               (SELECT root_id FROM approval_corrections WHERE approval_id = first.id), first.id) FROM first) \
             SELECT COALESCE((SELECT created_at FROM approvals WHERE id = root.id), ''), root.id FROM root",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .db()
    };
    let (a, b) = (root(a)?, root(b)?);
    if a.1 == b.1 {
        return Ok(());
    }
    let (first, later) = if a <= b { (a, b) } else { (b, a) };
    c.execute(
        "UPDATE approval_corrections SET root_id = ?2 WHERE root_id = ?1",
        params![later.1, first.1],
    )
    .db()?;
    c.execute(
        "INSERT OR REPLACE INTO approval_corrections(approval_id, corrects_id, root_id, created_at) \
         VALUES(?1, ?2, ?2, ?3)",
        params![later.1, first.1, later.0],
    )
    .db()?;
    Ok(())
}
