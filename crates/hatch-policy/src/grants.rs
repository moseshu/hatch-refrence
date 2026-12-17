//! Standing grants ("常设授权").
//!
//! A grant pre-approves a class of action for a set of recipients, optionally
//! limited by use count and expiry. By default a grant does **not** apply when
//! the triggering context contains untrusted content (e.g. a reply drafted from
//! an incoming mail) — the user must opt into that explicitly.
//!
//! Version binding: a grant records the versions it was used under — the
//! policy configuration ([`POLICY_SUBJECT`]) and the definition of each tool
//! it waived approval for ([`tool_subject`]). A subject is bound on the
//! grant's first use under it; afterwards a different version of the same
//! subject means the user's earlier consent no longer covers what is being
//! asked, so the grant is invalidated (revoked, with an audit record naming
//! the old and new versions) and the action goes to the approval queue.
//!
//! Third-party tool grants ([`ActionClass::ThirdPartyCall`]) are stricter:
//! they name structured targets (`mcp:<server>/<tool>`, `mcp:<server>/*` or
//! `*`, never a model-facing registry name) and are bound at creation to
//! the exact confirmed version of every tool they cover. They never bind
//! on first use, so they cover only the tool versions the user had
//! confirmed when granting: not a later version, not a tool added later.
//!
//! Sub-agent processes get grants lent to them: [`GrantStore::reserve`]
//! moves a grant's remaining uses to the child for the run, so neither the
//! parent nor another child can use them concurrently, and
//! [`GrantStore::refund`] returns what the child did not use.

use crate::action::ActionClass;
use hatch_core::time::{parse_rfc3339, to_rfc3339, Timestamp};
use hatch_core::{ids, Error, Result};
use hatch_store::{params, rusqlite, Db, DbResultExt, OptionalExtension};
use serde::Serialize;
use std::collections::BTreeMap;

/// Binding subject for the policy configuration a grant was used under.
pub const POLICY_SUBJECT: &str = "policy";

/// Binding subject for one tool's definition: its registry name, or for a
/// third-party tool its structured target ([`mcp_target`]).
pub fn tool_subject(tool: &str) -> String {
    format!("tool:{tool}")
}

/// The security identity of one MCP tool: `mcp:<server>/<tool>`. Server
/// names cannot contain `/`, so the first `/` is the boundary; tool names
/// cannot contain `/` either. Never derived from the registry name the
/// model sees (`mcp_<server>_<tool>` is ambiguous across servers).
pub fn mcp_target(server: &str, tool: &str) -> String {
    format!("mcp:{server}/{tool}")
}

/// Approvals and grants bind to the definition within one trust epoch.
pub fn mcp_version(digest: &str, epoch: i64) -> String {
    format!("{digest}#e{epoch}")
}

/// Check the persisted decision only. A caller about to change grants or
/// approvals must hold the same write transaction through that change.
pub fn require_mcp_version(db: &Db, server: &str, tool: &str, version: &str) -> Result<()> {
    let live = db.conn().query_row(
        "SELECT trusted_digest, epoch FROM mcp_tool_trust
         WHERE server = ?1 AND tool = ?2 AND state = 'trusted'",
        params![server, tool],
        |r| Ok(mcp_version(&r.get::<_, String>(0)?, r.get(1)?)),
    ).optional().db()?;
    if live.as_deref() != Some(version) {
        return Err(Error::Denied(format!(
            "MCP 工具 {server}/{tool} 当前未以此版本受信任（已停用待复核或已重新确认），请重新载入工具列表；未提交审批"
        )));
    }
    Ok(())
}

/// Split an [`mcp_target`] into server and tool.
pub fn split_mcp_target(target: &str) -> Option<(&str, &str)> {
    let (server, tool) = target.strip_prefix("mcp:")?.split_once('/')?;
    (!server.is_empty() && !tool.is_empty() && !tool.contains('/')).then_some((server, tool))
}

#[derive(Clone, Debug, Serialize)]
pub struct Grant {
    pub id: String,
    pub class: ActionClass,
    /// `*`, `*@corp.com` or exact addresses.
    pub recipients: Vec<String>,
    pub max_uses: Option<i64>,
    pub used: i64,
    pub allow_when_tainted: bool,
    pub expires_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub revoked: bool,
    pub note: String,
    /// Subject → version digest this grant is bound to (see module docs).
    pub bindings: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct NewGrant {
    pub class: ActionClass,
    pub recipients: Vec<String>,
    pub max_uses: Option<i64>,
    pub allow_when_tainted: bool,
    pub expires_at: Option<Timestamp>,
    pub note: String,
}

/// Does `addr` match a recipient pattern?
pub fn pattern_matches(pattern: &str, addr: &str) -> bool {
    let p = pattern.trim().to_ascii_lowercase();
    let a = addr.trim().to_ascii_lowercase();
    if p == "*" {
        return true;
    }
    match p.strip_prefix("*@") {
        Some(domain) => a.rsplit_once('@').map(|(_, d)| d == domain).unwrap_or(false),
        None => p == a,
    }
}

/// Shell metacharacters that would let a command escape a prefix grant.
const SHELL_META: &[char] = &[';', '&', '|', '$', '`', '<', '>', '(', ')', '{', '}', '!', '\n', '\\', '*', '?', '~'];

/// `cargo test` (exact) or `cargo test*` (prefix, but the rest must be plain arguments).
pub fn command_pattern_matches(pattern: &str, command: &str) -> bool {
    let (p, c) = (pattern.trim(), command.trim());
    if p == c {
        return true;
    }
    match p.strip_suffix('*') {
        Some(prefix) => c.starts_with(prefix) && !c[prefix.len()..].contains(SHELL_META) && !prefix.contains(SHELL_META),
        None => false,
    }
}

/// `*`, an exact workspace-relative path, or `dir/*` / `dir/**` for a subtree.
pub fn path_pattern_matches(pattern: &str, path: &str) -> bool {
    let (p, a) = (pattern.trim().trim_start_matches("./"), path.trim().trim_start_matches("./"));
    if a.split('/').any(|seg| seg == "..") {
        return false;
    }
    if p == "*" || p == a {
        return true;
    }
    let dir = p.strip_suffix("/**").or_else(|| p.strip_suffix("/*"));
    match dir {
        Some(d) if p.ends_with("/**") => a.starts_with(&format!("{d}/")),
        Some(d) => a.strip_prefix(&format!("{d}/")).map(|rest| !rest.contains('/')).unwrap_or(false),
        None => false,
    }
}

/// A third-party grant pattern: `*` (every confirmed third-party tool at
/// grant time), `mcp:<server>/*` (one server) or `mcp:<server>/<tool>`.
pub fn valid_third_party_pattern(pattern: &str) -> bool {
    pattern == "*" || split_mcp_target(pattern).is_some_and(|(_, t)| t == "*" || !t.contains('*'))
}

/// Does a third-party pattern cover `target`? Byte-for-byte: no trimming,
/// no case folding, and a server pattern names the server exactly.
pub fn third_party_pattern_matches(pattern: &str, target: &str) -> bool {
    let Some((server, tool)) = split_mcp_target(target) else { return false };
    if pattern == "*" {
        return true;
    }
    match split_mcp_target(pattern) {
        Some((s, "*")) => s == server,
        Some((s, t)) => s == server && t == tool,
        None => false,
    }
}

/// `*`, an exact host, or `*.example.com` (sub-domains only).
pub fn host_pattern_matches(pattern: &str, host: &str) -> bool {
    let (p, h) = (pattern.trim().to_ascii_lowercase(), host.trim().to_ascii_lowercase());
    if p == "*" || p == h {
        return true;
    }
    p.strip_prefix("*.").map(|d| h.ends_with(&format!(".{d}"))).unwrap_or(false)
}

impl Grant {
    pub fn is_active(&self, now: &Timestamp) -> bool {
        !self.revoked
            && self.expires_at.map(|e| e > *now).unwrap_or(true)
            && self.max_uses.map(|m| self.used < m).unwrap_or(true)
    }

    /// Every recipient must be covered. Actions without recipients need `*` or no patterns.
    pub fn covers(&self, recipients: &[String]) -> bool {
        if recipients.is_empty() {
            return self.recipients.is_empty() || self.recipients.iter().any(|p| p == "*");
        }
        let matches = |p: &str, r: &str| match self.class {
            ActionClass::ExecCommand => command_pattern_matches(p, r),
            ActionClass::WriteFile => path_pattern_matches(p, r),
            ActionClass::FetchWeb | ActionClass::BrowserSubmit => host_pattern_matches(p, r),
            ActionClass::ThirdPartyCall => third_party_pattern_matches(p, r),
            _ => pattern_matches(p, r),
        };
        recipients.iter().all(|r| self.recipients.iter().any(|p| matches(p, r)))
    }

    /// Third-party grants never bind on first use (see module docs).
    pub fn binds_at_creation(&self) -> bool {
        self.class == ActionClass::ThirdPartyCall
    }

    /// Whether the grant's bindings cover every tool in `versions`: always
    /// for grants that bind on first use; for third-party grants, only
    /// tools bound when the grant was made.
    pub fn covers_versions(&self, versions: &BTreeMap<String, String>) -> bool {
        !self.binds_at_creation()
            || versions
                .keys()
                .filter(|s| s.starts_with("tool:"))
                .all(|s| self.bindings.contains_key(s))
    }

    /// Subjects bound to a different version than `versions` names.
    /// A subject the grant has not been used under yet is no conflict.
    pub fn version_conflicts(&self, versions: &BTreeMap<String, String>) -> Vec<String> {
        versions
            .iter()
            .filter(|(subject, digest)| self.bindings.get(*subject).is_some_and(|bound| bound != *digest))
            .map(|(subject, _)| subject.clone())
            .collect()
    }
}

pub struct GrantStore<'a> {
    db: &'a Db,
}

const COLS: &str = "id, action_class, recipients, max_uses, used, allow_when_tainted, expires_at, created_at, revoked, note, bindings_json";

fn row_to_grant(r: &rusqlite::Row) -> rusqlite::Result<Grant> {
    let class: String = r.get(1)?;
    let recips: String = r.get(2)?;
    let exp: Option<String> = r.get(6)?;
    let created: String = r.get(7)?;
    Ok(Grant {
        id: r.get(0)?,
        class: ActionClass::parse(&class).unwrap_or(ActionClass::Payment),
        recipients: serde_json::from_str(&recips).unwrap_or_default(),
        max_uses: r.get(3)?,
        used: r.get(4)?,
        allow_when_tainted: r.get::<_, i64>(5)? != 0,
        expires_at: exp.and_then(|e| parse_rfc3339(&e).ok()),
        created_at: parse_rfc3339(&created).unwrap_or_default(),
        revoked: r.get::<_, i64>(8)? != 0,
        note: r.get(9)?,
        bindings: serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_default(),
    })
}

impl<'a> GrantStore<'a> {
    pub fn new(db: &'a Db) -> Self {
        GrantStore { db }
    }

    /// Add a grant that binds on first use. Third-party grants must be
    /// created with [`GrantStore::add_bound`].
    pub fn add(&self, g: &NewGrant, now: &Timestamp) -> Result<String> {
        self.add_bound(g, &BTreeMap::new(), now)
    }

    /// Add a grant already bound to `bindings` (subject → version). A
    /// third-party grant must be bound to the confirmed version of every
    /// tool it covers, and each bound tool must be within its patterns.
    pub fn add_bound(&self, g: &NewGrant, bindings: &BTreeMap<String, String>, now: &Timestamp) -> Result<String> {
        let id = ids::random_id("grt");
        self.insert(&id, g, bindings, now)?;
        self.db.audit("user", "grant_added", &format!("{id} class={} recipients={:?}", g.class.as_str(), g.recipients))?;
        Ok(id)
    }

    /// Copy a grant into another database under its original id (a
    /// sub-agent process seeding the grants lent to it).
    pub fn seed(&self, id: &str, g: &NewGrant, bindings: &BTreeMap<String, String>, now: &Timestamp) -> Result<()> {
        self.insert(id, g, bindings, now)
    }

    fn insert(&self, id: &str, g: &NewGrant, bindings: &BTreeMap<String, String>, now: &Timestamp) -> Result<()> {
        if g.class == ActionClass::Payment {
            return Err(Error::Denied("payments can never be pre-approved".into()));
        }
        if g.class == ActionClass::SendMessage && g.recipients.is_empty() {
            return Err(Error::Invalid("a send grant must name recipients (address, *@domain or *)".into()));
        }
        if g.class == ActionClass::ThirdPartyCall {
            if g.recipients.is_empty() || !g.recipients.iter().all(|p| valid_third_party_pattern(p)) {
                return Err(Error::Invalid(
                    "a third-party tool grant must name tools as mcp:<server>/<tool>, mcp:<server>/* or *".into(),
                ));
            }
            let tools: Vec<&str> = bindings.keys().filter_map(|s| s.strip_prefix("tool:")).collect();
            if tools.is_empty() {
                return Err(Error::Invalid(
                    "a third-party tool grant must be bound to the confirmed versions of the tools it covers".into(),
                ));
            }
            if let Some(stray) = tools.iter().find(|t| !g.recipients.iter().any(|p| third_party_pattern_matches(p, t))) {
                return Err(Error::Invalid(format!("bound tool {stray} is outside the grant's patterns")));
            }
        }
        self.db
            .conn()
            .execute(
                &format!("INSERT INTO grants({COLS}) VALUES(?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, 0, ?8, ?9)"),
                params![
                    id,
                    g.class.as_str(),
                    serde_json::to_string(&g.recipients)?,
                    g.max_uses,
                    g.allow_when_tainted as i64,
                    g.expires_at.map(|e| to_rfc3339(&e)),
                    to_rfc3339(now),
                    g.note,
                    serde_json::to_string(bindings)?
                ],
            )
            .db()?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<Grant>> {
        self.db
            .conn()
            .query_row(&format!("SELECT {COLS} FROM grants WHERE id = ?1"), params![id], row_to_grant)
            .optional()
            .db()
    }

    /// Lend a limited grant's remaining uses to a sub-agent process: in one
    /// transaction, mark them all used here and return how many were lent
    /// (`None` when the grant is not live, has no uses left, or is
    /// unlimited — an unlimited grant needs no reservation). Pair with
    /// [`GrantStore::refund`] once the child reports what it used; uses of
    /// a child that never reports stay spent.
    pub fn reserve(&self, id: &str, now: &Timestamp) -> Result<Option<i64>> {
        let lent = self.db.transaction(|c| {
            let grant = c
                .query_row(&format!("SELECT {COLS} FROM grants WHERE id = ?1"), params![id], row_to_grant)
                .optional()
                .db()?;
            let Some(grant) = grant else { return Ok(None) };
            let Some(max) = grant.max_uses else { return Ok(None) };
            if !grant.is_active(now) {
                return Ok(None);
            }
            let n = c
                .execute(
                    "UPDATE grants SET used = ?2 WHERE id = ?1 AND revoked = 0 AND used = ?3",
                    params![id, max, grant.used],
                )
                .db()?;
            Ok((n == 1).then_some(max - grant.used))
        })?;
        if let Some(n) = lent {
            self.db.audit("policy", "grant_reserved", &format!("{id} lent {n} use(s) to a sub-agent"))?;
        }
        Ok(lent)
    }

    /// Return `n` lent uses a sub-agent did not use.
    pub fn refund(&self, id: &str, n: i64) -> Result<()> {
        if n <= 0 {
            return Ok(());
        }
        self.db
            .conn()
            .execute("UPDATE grants SET used = MAX(0, used - ?2) WHERE id = ?1", params![id, n])
            .db()?;
        self.db.audit("policy", "grant_refunded", &format!("{id} {n} unused use(s) returned"))
    }

    pub fn list(&self) -> Result<Vec<Grant>> {
        let conn = self.db.conn();
        let mut st = conn.prepare(&format!("SELECT {COLS} FROM grants ORDER BY created_at")).db()?;
        let rows = st.query_map([], row_to_grant).db()?;
        rows.collect::<rusqlite::Result<Vec<_>>>().db()
    }

    pub fn active_for(&self, class: ActionClass, now: &Timestamp) -> Result<Vec<Grant>> {
        Ok(self.list()?.into_iter().filter(|g| g.class == class && g.is_active(now)).collect())
    }

    pub fn revoke(&self, id: &str) -> Result<()> {
        let n = self.db.conn().execute("UPDATE grants SET revoked = 1 WHERE id = ?1", params![id]).db()?;
        if n == 0 {
            return Err(Error::NotFound(format!("grant {id}")));
        }
        self.db.audit("user", "grant_revoked", id)
    }

    /// Record one use of a grant.
    pub fn consume(&self, id: &str) -> Result<()> {
        self.db.conn().execute("UPDATE grants SET used = used + 1 WHERE id = ?1", params![id]).db()?;
        Ok(())
    }

    /// Atomically use a grant under `versions`: in one immediate
    /// transaction, re-read it, require it to be live (not revoked, not
    /// expired, uses left) and free of version conflicts, bind every
    /// subject not yet bound, and count the use. Returns `false` (and
    /// changes nothing) when any check fails — e.g. another process used
    /// the last use, revoked it, or bound it to another version since the
    /// caller's [`GrantStore::usable_for`] — in which case the action must
    /// not run on this grant.
    pub fn consume_under(&self, id: &str, versions: &BTreeMap<String, String>, now: &Timestamp) -> Result<bool> {
        let added = self.db.transaction(|c| {
            let grant = c
                .query_row(&format!("SELECT {COLS} FROM grants WHERE id = ?1"), params![id], row_to_grant)
                .optional()
                .db()?;
            let Some(grant) = grant else { return Ok(None) };
            if !grant.is_active(now) || !grant.version_conflicts(versions).is_empty() || !grant.covers_versions(versions) {
                return Ok(None);
            }
            let mut bindings = grant.bindings.clone();
            let mut added = Vec::new();
            for (subject, digest) in versions {
                if !bindings.contains_key(subject) {
                    bindings.insert(subject.clone(), digest.clone());
                    added.push(subject.clone());
                }
            }
            let n = c
                .execute(
                    "UPDATE grants SET used = used + 1, bindings_json = ?2 WHERE id = ?1 AND revoked = 0",
                    params![id, serde_json::to_string(&bindings)?],
                )
                .db()?;
            Ok(if n == 1 { Some(added) } else { None })
        })?;
        match added {
            None => Ok(false),
            Some(added) => {
                if !added.is_empty() {
                    self.db.audit("policy", "grant_bound", &format!("{id} subjects={added:?}"))?;
                }
                Ok(true)
            }
        }
    }

    /// Bind subjects without consuming a use (e.g. the policy version at
    /// creation, or bindings copied from a parent process's grant).
    pub fn bind(&self, id: &str, versions: &BTreeMap<String, String>) -> Result<()> {
        let conn = self.db.conn();
        let current: String = conn
            .query_row("SELECT bindings_json FROM grants WHERE id = ?1", params![id], |r| r.get(0))
            .db()?;
        let mut bindings: BTreeMap<String, String> = serde_json::from_str(&current).unwrap_or_default();
        for (subject, digest) in versions {
            bindings.entry(subject.clone()).or_insert_with(|| digest.clone());
        }
        conn.execute(
            "UPDATE grants SET bindings_json = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(&bindings)?],
        )
        .db()?;
        Ok(())
    }

    /// Invalidate a grant whose consent no longer covers what it would
    /// waive. Like a revocation it is final; the audit names why.
    pub fn invalidate(&self, id: &str, reason: &str) -> Result<()> {
        let n = self
            .db
            .conn()
            .execute("UPDATE grants SET revoked = 1 WHERE id = ?1 AND revoked = 0", params![id])
            .db()?;
        if n > 0 {
            self.db.audit("policy", "grant_invalidated", &format!("{id} — {reason}"))?;
        }
        Ok(())
    }

    /// Active grants of `class` that may be used under `versions`. Grants
    /// bound to a different version of any subject are invalidated on the
    /// way (the change voids them, whether or not this request would have
    /// matched their recipients).
    pub fn usable_for(&self, class: ActionClass, versions: &BTreeMap<String, String>, now: &Timestamp) -> Result<Vec<Grant>> {
        let mut usable = Vec::new();
        for g in self.active_for(class, now)? {
            let conflicts = g.version_conflicts(versions);
            if conflicts.is_empty() {
                usable.push(g);
                continue;
            }
            let detail: Vec<String> = conflicts
                .iter()
                .map(|s| {
                    format!(
                        "{s}: {} → {}",
                        hatch_core::digest::short(&g.bindings[s]),
                        hatch_core::digest::short(&versions[s])
                    )
                })
                .collect();
            self.invalidate(&g.id, &format!("版本变化，原授权失效：{}", detail.join("; ")))?;
        }
        Ok(usable)
    }

    /// Invalidate every live grant bound to `subject` at a version other
    /// than `keep` (`None`: any version — the subject is gone). Returns the
    /// invalidated ids.
    pub fn invalidate_subject(&self, subject: &str, keep: Option<&str>, reason: &str) -> Result<Vec<String>> {
        self.invalidate_subject_where(subject, |bound| keep != Some(bound), reason)
    }

    /// Invalidate every live grant bound to `subject` at a version `stale`
    /// accepts; grants bound at any other version are left alone. Returns
    /// the invalidated ids.
    pub fn invalidate_subject_where(
        &self,
        subject: &str,
        stale: impl Fn(&str) -> bool,
        reason: &str,
    ) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for g in self.list()?.into_iter().filter(|g| !g.revoked) {
            let Some(bound) = g.bindings.get(subject) else { continue };
            if !stale(bound) {
                continue;
            }
            self.invalidate(&g.id, &format!("{reason}（{subject} 原版本 {}）", hatch_core::digest::short(bound)))?;
            out.push(g.id);
        }
        Ok(out)
    }
}

#[cfg(test)]
#[path = "../tests/unit/grants.rs"]
mod tests;
