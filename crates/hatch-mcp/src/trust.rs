//! Trust records for third-party MCP tools.
//!
//! A tool's identity is the digest of its server's identity (how the server
//! is launched or reached, see [`McpServerConfig::identity_value`]) together
//! with the tool's complete original definition as the server sent it
//! ([`ToolInfo::raw`]) and, if the user's configuration declares that it only
//! reads, that declaration: consent to a read is not consent to a write.
//! How the definition is later rendered for the model
//! (truncation, envelopes) is not part of it.
//!
//! Every listing is reconciled against the stored record before any tool is
//! offered to the model:
//!
//! | record            | listing              | result                         |
//! |-------------------|----------------------|--------------------------------|
//! | none              | present              | `trusted` only if the server's config trusts new tools, else `held` (`new`) |
//! | `trusted` at D    | present at D         | offered                        |
//! | `trusted` at D    | present at D′        | `held` (`changed`, `server_changed` when the server identity moved, `declaration_changed` when only the read-only declaration did) |
//! | `trusted`/`held`  | absent               | `removed`                      |
//! | `removed`         | present (any digest) | `held` (`readded`)             |
//! | `held`            | present              | stays `held`, last-seen version updated |
//!
//! Only `trusted` tools are offered. A held tool comes back only when the
//! user confirms the exact version they reviewed ([`TrustStore::confirm`]).
//!
//! Whenever a tool stops being trusted at its old version (held or
//! removed), its trust **epoch** goes up, standing grants bound to it are
//! invalidated, and every pending or approved `mcp_call` approval for it
//! that was never attempted is invalidated for good (one the action ledger
//! shows as done or interrupted keeps that outcome). Approvals and grants bind to the digest *and* the
//! epoch ([`trusted_version`]), so consent given before a withdrawal never
//! revives when the same definition is trusted again. The cleanup voids
//! only consent bound to an epoch before the withdrawal's: consent given
//! under a confirmation another process recorded right after the
//! withdrawal (same or later epoch) is never touched by it.
//!
//! The digest detects observable definition changes only; it cannot show
//! that the server's behaviour still matches its description.

use crate::types::{declares_read_only, server_part, McpServerConfig, ToolInfo};
use hatch_core::digest::{short, version_digest};
use hatch_core::time::{parse_rfc3339, to_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use hatch_policy::{mcp_target, third_party_pattern_matches, tool_subject, ApprovalQueue, ApprovalStatus, GrantStore};
use std::collections::BTreeMap;
use hatch_store::{params, rusqlite, Db, DbResultExt, OptionalExtension};
use hatch_tools::executors::PAYLOAD_VERSION_KEY;
use serde::Serialize;
use serde_json::{json, Value};

/// The value a tool's version is computed from: server identity plus the
/// full original definition, marked if the user declares that the tool only
/// reads. Stored as the reviewable definition. `server_identity` is a
/// [`McpServerConfig::identity_value`]; what it declares about other tools
/// is left out.
pub fn tool_definition(server_identity: &Value, raw: &Value) -> Value {
    let mut def = json!({"server": server_part(server_identity), "tool": raw});
    if raw["name"].as_str().is_some_and(|name| declares_read_only(server_identity, name)) {
        def["read_only"] = json!(true);
    }
    def
}

/// Whether `def`, a [`tool_definition`] of `tool`, was made under what
/// `server_identity` says about the server and about this tool.
fn made_under(def: &Value, server_identity: &Value, tool: &str) -> bool {
    def["server"] == server_part(server_identity)
        && (def["read_only"] == true) == declares_read_only(server_identity, tool)
}

/// Version digest of one MCP tool (see the module docs).
pub fn tool_digest(server_identity: &Value, raw: &Value) -> String {
    version_digest("mcp.tool", &tool_definition(server_identity, raw))
}

/// The grant binding subject of one MCP tool, by its structured identity
/// (`tool:mcp:<server>/<tool>`), never by the model-facing registry name.
pub fn tool_subject_for(server: &str, tool: &str) -> String {
    tool_subject(&mcp_target(server, tool))
}

pub use hatch_policy::grants::mcp_version as trusted_version;

/// Split a [`trusted_version`] into digest and epoch.
pub fn split_trusted_version(version: &str) -> Option<(&str, i64)> {
    let (digest, epoch) = version.rsplit_once("#e")?;
    Some((digest, epoch.parse().ok()?))
}

/// Whether consent bound at `version` predates `epoch`. Consent with no
/// version, or one that is not a [`trusted_version`], counts as older.
fn bound_before(version: Option<&str>, epoch: i64) -> bool {
    version.and_then(split_trusted_version).is_none_or(|(_, e)| e < epoch)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustState {
    Trusted,
    Held,
    Removed,
}

impl TrustState {
    pub fn as_str(&self) -> &'static str {
        match self {
            TrustState::Trusted => "trusted",
            TrustState::Held => "held",
            TrustState::Removed => "removed",
        }
    }

    fn parse(s: &str) -> TrustState {
        match s {
            "trusted" => TrustState::Trusted,
            "removed" => TrustState::Removed,
            // Anything unexpected is withheld, never offered.
            _ => TrustState::Held,
        }
    }
}

/// Why a tool is held or was last trusted.
pub mod reason {
    /// First seen; waiting for the user's confirmation.
    pub const NEW: &str = "new";
    /// First seen; trusted because the server config trusts new tools.
    pub const NEW_BY_CONFIG: &str = "new_trusted_by_config";
    /// The definition changed.
    pub const CHANGED: &str = "changed";
    /// Same name, but the server is launched or reached differently.
    pub const SERVER_CHANGED: &str = "server_changed";
    /// The user's configuration started or stopped declaring that the tool
    /// only reads.
    pub const DECLARATION_CHANGED: &str = "declaration_changed";
    /// It disappeared from the listing and came back.
    pub const READDED: &str = "readded";
    /// It disappeared from the listing.
    pub const REMOVED: &str = "removed";
    /// Its server was removed from the configuration or disabled.
    pub const SERVER_REMOVED: &str = "server_removed";
    /// The user confirmed the reviewed version.
    pub const CONFIRMED: &str = "confirmed";
    /// Trusted in a sub-agent's scratch store because its parent offers
    /// exactly this version.
    pub const INHERITED: &str = "inherited";
}

#[derive(Clone, Debug, Serialize)]
pub struct TrustRecord {
    pub server: String,
    pub tool: String,
    pub state: TrustState,
    pub reason: String,
    /// The version the user confirmed (or the config trusted); empty when
    /// the tool was never trusted.
    pub trusted_digest: String,
    pub trusted_def: Value,
    /// The version last seen from the server; empty once removed.
    pub observed_digest: String,
    pub observed_def: Value,
    pub updated_at: Timestamp,
    /// How many times this tool has been withdrawn (see module docs).
    pub epoch: i64,
}

impl TrustRecord {
    /// Offered to the model at `digest`.
    pub fn trusts(&self, digest: &str) -> bool {
        self.state == TrustState::Trusted && self.trusted_digest == digest
    }

    /// The version consent binds to while trusted at `digest`.
    pub fn version_for(&self, digest: &str) -> Option<String> {
        self.trusts(digest).then(|| trusted_version(digest, self.epoch))
    }

    /// What identifies this record's trust decision: any withdrawal (new
    /// epoch), confirmation (state, trusted digest) or new observation
    /// changes it. See [`Seen`].
    pub fn stamp(&self) -> String {
        format!("{}|{}|{}|{}", self.epoch, self.state.as_str(), self.trusted_digest, self.observed_digest)
    }
}

/// The trust records as they were right before a configuration reading
/// was taken: `mcp:<server>/<tool>` → [`TrustRecord::stamp`]. A change that
/// reading confirms is recorded from that very reading (never from a later
/// re-read, which may already show the old configuration again), but only
/// for records still as they were when it was taken: a record another
/// process changed since acted on a reading at least as recent, and its
/// decision stands.
pub type Seen = BTreeMap<String, String>;

/// Outcome of reconciling one server's listing.
#[derive(Clone, Debug, Default)]
pub struct Reconciled {
    /// Listed tools that may be offered, in listing order.
    pub trusted: Vec<ToolInfo>,
    /// Trust epoch of each offered tool, by tool name.
    pub epochs: std::collections::HashMap<String, i64>,
    /// Tools withheld from the model, with why.
    pub held: Vec<TrustRecord>,
}

pub struct TrustStore<'a> {
    db: &'a Db,
}

const COLS: &str = "server, tool, state, reason, trusted_digest, trusted_def, observed_digest, observed_def, updated_at, epoch";

fn parse_def(s: String) -> Value {
    if s.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&s).unwrap_or(Value::Null)
    }
}

fn row_to_record(r: &rusqlite::Row) -> rusqlite::Result<TrustRecord> {
    let state: String = r.get(2)?;
    let updated: String = r.get(8)?;
    Ok(TrustRecord {
        server: r.get(0)?,
        tool: r.get(1)?,
        state: TrustState::parse(&state),
        reason: r.get(3)?,
        trusted_digest: r.get(4)?,
        trusted_def: parse_def(r.get(5)?),
        observed_digest: r.get(6)?,
        observed_def: parse_def(r.get(7)?),
        updated_at: parse_rfc3339(&updated).unwrap_or_default(),
        epoch: r.get(9)?,
    })
}

fn def_text(v: &Value) -> String {
    if v.is_null() {
        String::new()
    } else {
        v.to_string()
    }
}

impl<'a> TrustStore<'a> {
    pub fn new(db: &'a Db) -> Self {
        TrustStore { db }
    }

    pub fn get(&self, server: &str, tool: &str) -> Result<Option<TrustRecord>> {
        self.db
            .conn()
            .query_row(
                &format!("SELECT {COLS} FROM mcp_tool_trust WHERE server = ?1 AND tool = ?2"),
                params![server, tool],
                row_to_record,
            )
            .optional()
            .db()
    }

    /// Records, optionally only those in `state`, ordered by server and tool.
    pub fn list(&self, state: Option<TrustState>) -> Result<Vec<TrustRecord>> {
        let conn = self.db.conn();
        let mut st = conn
            .prepare(&format!("SELECT {COLS} FROM mcp_tool_trust ORDER BY server, tool"))
            .db()?;
        let rows = st.query_map([], row_to_record).db()?;
        let all = rows.collect::<rusqlite::Result<Vec<_>>>().db()?;
        Ok(all.into_iter().filter(|r| state.is_none_or(|s| r.state == s)).collect())
    }

    /// Unconditional upsert. Only for a sub-agent's scratch store
    /// ([`TrustStore::inherit`]), which no other process writes; every
    /// write to a shared store is conditional ([`TrustStore::insert_new`],
    /// [`TrustStore::put_if_unchanged`]) so it never overwrites a decision
    /// another process recorded after this one read the record.
    fn put(&self, r: &TrustRecord) -> Result<()> {
        self.db
            .conn()
            .execute(
                &format!(
                    "INSERT INTO mcp_tool_trust({COLS}) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(server, tool) DO UPDATE SET state = excluded.state,
                       reason = excluded.reason, trusted_digest = excluded.trusted_digest,
                       trusted_def = excluded.trusted_def, observed_digest = excluded.observed_digest,
                       observed_def = excluded.observed_def, updated_at = excluded.updated_at,
                       epoch = excluded.epoch"
                ),
                params![
                    r.server,
                    r.tool,
                    r.state.as_str(),
                    r.reason,
                    r.trusted_digest,
                    def_text(&r.trusted_def),
                    r.observed_digest,
                    def_text(&r.observed_def),
                    to_rfc3339(&r.updated_at),
                    r.epoch
                ],
            )
            .db()?;
        Ok(())
    }

    /// Record a tool seen for the first time, only if no record exists
    /// yet. Returns whether it was written: `false` when another process
    /// recorded the tool after this one found none.
    fn insert_new(&self, r: &TrustRecord) -> Result<bool> {
        let inserted = self
            .db
            .conn()
            .execute(
                &format!(
                    "INSERT INTO mcp_tool_trust({COLS}) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(server, tool) DO NOTHING"
                ),
                params![
                    r.server,
                    r.tool,
                    r.state.as_str(),
                    r.reason,
                    r.trusted_digest,
                    def_text(&r.trusted_def),
                    r.observed_digest,
                    def_text(&r.observed_def),
                    to_rfc3339(&r.updated_at),
                    r.epoch
                ],
            )
            .db()?;
        Ok(inserted == 1)
    }

    /// The stored record of a tool another process changed (or created)
    /// after this one read it: that decision stands, and is what this
    /// observation now sees.
    fn current(&self, server: &str, tool: &str) -> Result<TrustRecord> {
        self.get(server, tool)?
            .ok_or_else(|| Error::NotFound(format!("MCP tool {server}/{tool}")))
    }

    /// A tool stopped being trusted at its old version: bump its epoch,
    /// record it, audit both versions, and void the grants and the pending
    /// or approved calls that were bound to it.
    fn withdraw(&self, before: &TrustRecord, after: TrustRecord) -> Result<TrustRecord> {
        match self.try_withdraw(before, after)? {
            Some(after) => Ok(after),
            // Changed by another process since `before` was read: its
            // decision stands, and is what this observation now sees.
            None => self.current(&before.server, &before.tool),
        }
    }

    /// Write `before`'s conditional replacement: only if the stored record
    /// still has `before`'s trust decision ([`TrustRecord::stamp`]).
    /// Returns whether it was written.
    fn put_if_unchanged(&self, after: &TrustRecord, before: &TrustRecord) -> Result<bool> {
        let changed = self
            .db
            .conn()
            .execute(
                "UPDATE mcp_tool_trust SET state = ?3, reason = ?4, trusted_digest = ?5, trusted_def = ?6,
                   observed_digest = ?7, observed_def = ?8, updated_at = ?9, epoch = ?10
                 WHERE server = ?1 AND tool = ?2 AND epoch = ?11 AND state = ?12
                   AND trusted_digest = ?13 AND observed_digest = ?14",
                params![
                    after.server,
                    after.tool,
                    after.state.as_str(),
                    after.reason,
                    after.trusted_digest,
                    def_text(&after.trusted_def),
                    after.observed_digest,
                    def_text(&after.observed_def),
                    to_rfc3339(&after.updated_at),
                    after.epoch,
                    before.epoch,
                    before.state.as_str(),
                    before.trusted_digest,
                    before.observed_digest
                ],
            )
            .db()?;
        Ok(changed == 1)
    }

    /// [`TrustStore::withdraw`] as a conditional update: `None`, and
    /// nothing voided, when the record no longer has `before`'s decision.
    fn try_withdraw(&self, before: &TrustRecord, mut after: TrustRecord) -> Result<Option<TrustRecord>> {
        after.epoch = before.epoch + 1;
        if !self.put_if_unchanged(&after, before)? {
            return Ok(None);
        }
        self.db.audit(
            "mcp",
            "mcp_tool_withheld",
            &format!(
                "{}/{} {} → {} ({}) epoch {}: trusted {} observed {}",
                after.server,
                after.tool,
                before.state.as_str(),
                after.state.as_str(),
                after.reason,
                after.epoch,
                if before.trusted_digest.is_empty() { "—" } else { short(&before.trusted_digest) },
                if after.observed_digest.is_empty() { "—" } else { short(&after.observed_digest) }
            ),
        )?;
        self.void_consent_before(&after)?;
        Ok(Some(after))
    }

    /// The cleanup after a withdrawal recorded as `after`: void the grants
    /// and the pending or approved calls for its tool that were bound to an
    /// epoch before `after.epoch`. This runs after the record is written,
    /// not atomically with it, so another process may already have
    /// confirmed the tool again (in `after.epoch` or later) and given new
    /// consent; that consent is kept. Consent with no readable version is
    /// treated as old.
    fn void_consent_before(&self, after: &TrustRecord) -> Result<()> {
        let why = format!("MCP 工具 {}/{} 已停用待复核（{}）", after.server, after.tool, after.reason);
        GrantStore::new(self.db).invalidate_subject_where(
            &tool_subject_for(&after.server, &after.tool),
            |bound| bound_before(Some(bound), after.epoch),
            &why,
        )?;
        let queue = ApprovalQueue::new(self.db);
        for status in [ApprovalStatus::Pending, ApprovalStatus::Approved] {
            for a in queue.list(Some(status))? {
                let same_tool = a.kind == "mcp_call"
                    && a.payload.get("server").and_then(Value::as_str) == Some(after.server.as_str())
                    && a.payload.get("tool").and_then(Value::as_str) == Some(after.tool.as_str());
                if same_tool && bound_before(a.payload.get(PAYLOAD_VERSION_KEY).and_then(Value::as_str), after.epoch) {
                    queue.void_unattempted(&a.id, &format!("审批已失效：{why}；未执行"), &after.updated_at)?;
                }
            }
        }
        Ok(())
    }

    /// The current [`Seen`] stamps, for one server or all. Take it right
    /// before reading the configuration whose changes are to be recorded.
    pub fn seen(&self, server: Option<&str>) -> Result<Seen> {
        Ok(self
            .list(None)?
            .into_iter()
            .filter(|r| server.is_none_or(|s| r.server == s))
            .map(|r| (mcp_target(&r.server, &r.tool), r.stamp()))
            .collect())
    }

    /// Apply one observation of `tool` (present at `info`, or absent) and
    /// return the record afterwards. `trust_new` decides first sightings;
    /// `None` leaves a never-seen tool unrecorded (callers that only
    /// re-check an approved tool must not create records).
    fn observe_one(
        &self,
        server: &str,
        name: &str,
        server_identity: &Value,
        info: Option<&ToolInfo>,
        trust_new: Option<bool>,
        now: &Timestamp,
    ) -> Result<Option<TrustRecord>> {
        let existing = self.get(server, name)?;
        self.observe_as_read(server, name, server_identity, info, trust_new, existing, now)
    }

    /// [`TrustStore::observe_one`] from `existing`, the record as this
    /// observation read it. Every write is conditional on the stored record
    /// still being `existing`; when another process changed it meanwhile,
    /// that decision stands and is returned instead.
    #[allow(clippy::too_many_arguments)]
    fn observe_as_read(
        &self,
        server: &str,
        name: &str,
        server_identity: &Value,
        info: Option<&ToolInfo>,
        trust_new: Option<bool>,
        existing: Option<TrustRecord>,
        now: &Timestamp,
    ) -> Result<Option<TrustRecord>> {
        let Some(info) = info else {
            let Some(before) = existing else { return Ok(None) };
            if before.state == TrustState::Removed {
                return Ok(Some(before));
            }
            let after = TrustRecord {
                state: TrustState::Removed,
                reason: reason::REMOVED.into(),
                observed_digest: String::new(),
                observed_def: Value::Null,
                updated_at: *now,
                ..before.clone()
            };
            return Ok(Some(self.withdraw(&before, after)?));
        };
        let def = tool_definition(server_identity, &info.raw);
        let digest = tool_digest(server_identity, &info.raw);
        let Some(before) = existing else {
            let Some(trust_new) = trust_new else { return Ok(None) };
            let record = TrustRecord {
                server: server.into(),
                tool: name.into(),
                state: if trust_new { TrustState::Trusted } else { TrustState::Held },
                reason: if trust_new { reason::NEW_BY_CONFIG } else { reason::NEW }.into(),
                trusted_digest: if trust_new { digest.clone() } else { String::new() },
                trusted_def: if trust_new { def.clone() } else { Value::Null },
                observed_digest: digest.clone(),
                observed_def: def,
                updated_at: *now,
                epoch: 0,
            };
            if !self.insert_new(&record)? {
                return Ok(Some(self.current(server, name)?));
            }
            self.db.audit(
                "mcp",
                "mcp_tool_first_seen",
                &format!("{server}/{name} {} {}", record.state.as_str(), short(&digest)),
            )?;
            return Ok(Some(record));
        };
        let (state, unchanged_trusted, unchanged_held) = (
            before.state,
            before.trusted_digest == digest,
            before.observed_digest == digest,
        );
        match state {
            TrustState::Trusted if unchanged_trusted => Ok(Some(before)),
            TrustState::Trusted => {
                let why = if before.trusted_def["server"] != def["server"] {
                    reason::SERVER_CHANGED
                } else if before.trusted_def["tool"] == def["tool"] {
                    reason::DECLARATION_CHANGED
                } else {
                    reason::CHANGED
                };
                let after = TrustRecord {
                    state: TrustState::Held,
                    reason: why.into(),
                    observed_digest: digest,
                    observed_def: def,
                    updated_at: *now,
                    ..before.clone()
                };
                Ok(Some(self.withdraw(&before, after)?))
            }
            TrustState::Removed => {
                let after = TrustRecord {
                    state: TrustState::Held,
                    reason: reason::READDED.into(),
                    observed_digest: digest,
                    observed_def: def,
                    updated_at: *now,
                    ..before.clone()
                };
                Ok(Some(self.withdraw(&before, after)?))
            }
            TrustState::Held if unchanged_held => Ok(Some(before)),
            TrustState::Held => {
                let after = TrustRecord {
                    observed_digest: digest,
                    observed_def: def,
                    updated_at: *now,
                    ..before.clone()
                };
                if !self.put_if_unchanged(&after, &before)? {
                    return Ok(Some(self.current(server, name)?));
                }
                Ok(Some(after))
            }
        }
    }

    /// Reconcile a full listing from `config`'s server and return what may
    /// be offered. Tools recorded for this server but missing from the
    /// listing become `removed`.
    pub fn reconcile(
        &self,
        config: &McpServerConfig,
        listed: &[ToolInfo],
        now: &Timestamp,
    ) -> Result<Reconciled> {
        let identity = config.identity_value();
        let mut out = Reconciled::default();
        for info in listed {
            let record = self
                .observe_one(&config.name, &info.name, &identity, Some(info), Some(config.trust_new_tools), now)?
                .ok_or_else(|| Error::Invalid(format!("no trust record for {}/{}", config.name, info.name)))?;
            if record.trusts(&tool_digest(&identity, &info.raw)) {
                out.epochs.insert(info.name.clone(), record.epoch);
                out.trusted.push(info.clone());
            } else {
                out.held.push(record);
            }
        }
        for record in self.list(None)? {
            if record.server == config.name
                && record.state != TrustState::Removed
                && !listed.iter().any(|t| t.name == record.tool)
            {
                self.observe_one(&config.name, &record.tool, &identity, None, None, now)?;
            }
        }
        Ok(out)
    }

    /// Bring every record of `server` in line with the server's identity
    /// under the configuration in effect now (`None`: removed or disabled),
    /// without listing anything. This is the persistent invalidation event
    /// for a configuration change, independent of whether any old or new
    /// connection works:
    ///
    /// * server gone — every tool not already removed is withdrawn as
    ///   `server_removed`; if the server comes back, its tools need review
    ///   (`readded`);
    /// * server identity changed — every tool not already trusted, or
    ///   observed, under the new identity is withheld as `server_changed`
    ///   with no observed definition: what an old connection lists is never
    ///   recorded under the new identity, so the reviewable definition comes
    ///   only from a connection started under the new configuration;
    /// * a tool was declared to only read, or no longer is — that tool alone
    ///   is withheld as `declaration_changed` until the next listing shows it
    ///   for review under the new declaration.
    ///
    /// Each withdrawal bumps the epoch and voids the tool's grants and its
    /// never-attempted calls (see [`TrustStore::withdraw`]). Returns how
    /// many tools were withdrawn.
    pub fn sync_server(&self, server: &str, configured: Option<&Value>, now: &Timestamp) -> Result<usize> {
        self.sync_server_seen(server, configured, None, now)
    }

    /// [`TrustStore::sync_server`] for a configuration reading taken right
    /// after `seen` (see [`Seen`]): the change it shows is recorded now,
    /// from this reading, for every record still as it was then; records
    /// changed since, or created since, are left to the decision that
    /// changed them.
    pub fn sync_server_seen(
        &self,
        server: &str,
        configured: Option<&Value>,
        seen: Option<&Seen>,
        now: &Timestamp,
    ) -> Result<usize> {
        let mut withdrawn = 0;
        for before in self.list(None)?.into_iter().filter(|r| r.server == server) {
            if seen.is_some_and(|seen| seen.get(&mcp_target(&before.server, &before.tool)) != Some(&before.stamp())) {
                continue;
            }
            let after = match (configured, before.state) {
                (_, TrustState::Removed) => continue,
                (None, _) => TrustRecord {
                    state: TrustState::Removed,
                    reason: reason::SERVER_REMOVED.into(),
                    observed_digest: String::new(),
                    observed_def: Value::Null,
                    updated_at: *now,
                    ..before.clone()
                },
                (Some(id), TrustState::Trusted) if made_under(&before.trusted_def, id, &before.tool) => continue,
                // Held: already observed under this identity, or already
                // waiting for a connection under it to list the tool.
                (Some(id), TrustState::Held)
                    if before.observed_def.is_null() || made_under(&before.observed_def, id, &before.tool) =>
                {
                    continue
                }
                (Some(id), state) => {
                    let trusted = state == TrustState::Trusted;
                    let def = if trusted { &before.trusted_def } else { &before.observed_def };
                    let why = if def["server"] != server_part(id) {
                        reason::SERVER_CHANGED
                    } else if trusted {
                        reason::DECLARATION_CHANGED
                    } else {
                        // Waiting for review already, for this reason.
                        before.reason.as_str()
                    };
                    TrustRecord {
                        state: TrustState::Held,
                        reason: why.into(),
                        observed_digest: String::new(),
                        observed_def: Value::Null,
                        updated_at: *now,
                        ..before.clone()
                    }
                }
            };
            if self.try_withdraw(&before, after)?.is_some() {
                withdrawn += 1;
            }
        }
        Ok(withdrawn)
    }

    /// Bring every persisted trust record in line with a complete server
    /// configuration — the one on disk now, never an older snapshot. Every
    /// entry point runs this before it looks at any connection: enabled,
    /// validly named servers are synced to their configured identity, and
    /// every other server with trust records (removed, disabled, invalid
    /// name) is withdrawn as a whole ([`TrustStore::sync_server`]). Returns
    /// `(server, withdrawn tools, still configured)` for each server where
    /// something was withdrawn. A configuration that names a server more
    /// than once does not determine its identity: it is refused and nothing
    /// changes.
    pub fn sync_config(&self, servers: &[McpServerConfig], now: &Timestamp) -> Result<Vec<(String, usize, bool)>> {
        self.sync_config_seen(servers, None, now)
    }

    /// [`TrustStore::sync_config`] for a configuration read right after
    /// `seen` was taken (see [`Seen`]).
    pub fn sync_config_seen(
        &self,
        servers: &[McpServerConfig],
        seen: Option<&Seen>,
        now: &Timestamp,
    ) -> Result<Vec<(String, usize, bool)>> {
        let mut names = std::collections::BTreeSet::new();
        if let Some(dup) = servers.iter().find(|s| !names.insert(s.name.as_str())) {
            return Err(Error::Invalid(format!(
                "MCP 服务器 `{}` 在配置中出现多次，无法确定其身份",
                dup.name
            )));
        }
        let mut out = Vec::new();
        let mut configured: Vec<&str> = Vec::new();
        for cfg in servers.iter().filter(|s| s.enabled && crate::types::valid_server_name(&s.name)) {
            configured.push(&cfg.name);
            let n = self.sync_server_seen(&cfg.name, Some(&cfg.identity_value()), seen, now)?;
            if n > 0 {
                out.push((cfg.name.clone(), n, true));
            }
        }
        let mut gone: Vec<String> = self
            .list(None)?
            .into_iter()
            .map(|r| r.server)
            .filter(|s| !configured.contains(&s.as_str()))
            .collect();
        gone.sort();
        gone.dedup();
        for server in gone {
            let n = self.sync_server_seen(&server, None, seen, now)?;
            if n > 0 {
                out.push((server, n, false));
            }
        }
        Ok(out)
    }

    /// Record what a complete fresh listing shows for every tool already
    /// recorded for `server` (right before an approved call, or a direct
    /// CLI call): changes, removals and reappearances take effect for all
    /// of them, not just the one being called. Never creates records for
    /// tools seen for the first time; those wait for a full reconcile.
    pub fn recheck_listing(
        &self,
        server: &str,
        server_identity: &Value,
        listed: &[ToolInfo],
        now: &Timestamp,
    ) -> Result<()> {
        for record in self.list(None)?.into_iter().filter(|r| r.server == server) {
            let found = listed.iter().find(|t| t.name == record.tool);
            self.observe_one(server, &record.tool, server_identity, found, None, now)?;
        }
        Ok(())
    }

    /// Record `info` as trusted at its current version because a parent
    /// process offers it at exactly that version (sub-agent scratch stores
    /// only; the parent's own store holds the user's decision).
    pub fn inherit(&self, config: &McpServerConfig, info: &ToolInfo, epoch: i64, now: &Timestamp) -> Result<()> {
        let identity = config.identity_value();
        let def = tool_definition(&identity, &info.raw);
        let digest = tool_digest(&identity, &info.raw);
        self.put(&TrustRecord {
            server: config.name.clone(),
            tool: info.name.clone(),
            state: TrustState::Trusted,
            reason: reason::INHERITED.into(),
            trusted_digest: digest.clone(),
            trusted_def: def.clone(),
            observed_digest: digest,
            observed_def: def,
            updated_at: *now,
            epoch,
        })
    }

    /// The bindings a new third-party grant over `patterns` is created with
    /// ([`GrantStore::add_bound`]): every tool trusted right now whose
    /// target a pattern covers, at its confirmed version and epoch. The
    /// grant covers exactly these and nothing listed or confirmed later. A
    /// pattern that covers no trusted tool is an error.
    pub fn grant_bindings(&self, patterns: &[String]) -> Result<BTreeMap<String, String>> {
        let trusted = self.list(Some(TrustState::Trusted))?;
        let mut out = BTreeMap::new();
        for p in patterns {
            let covered: Vec<&TrustRecord> = trusted
                .iter()
                .filter(|r| third_party_pattern_matches(p, &mcp_target(&r.server, &r.tool)))
                .collect();
            if covered.is_empty() {
                return Err(Error::Invalid(format!(
                    "{p} 没有覆盖任何已确认的 MCP 工具（先用 `hatch mcp review` / `hatch mcp trust` 确认）"
                )));
            }
            for r in covered {
                out.insert(tool_subject_for(&r.server, &r.tool), trusted_version(&r.trusted_digest, r.epoch));
            }
        }
        Ok(out)
    }

    /// The last check before an MCP call goes out, shared by every caller
    /// (the approval executor and `hatch mcp call`) and run with the
    /// connection's client held, so no other call interleaves. The call may
    /// go out only if the configuration just read (`configured`: `None`
    /// when the host has no configuration to check, `Some(None)` when it no
    /// longer declares the server) declares the server with the identity
    /// the connection was made under and the tool as it was when it was
    /// trusted (only reading, or not), and the persisted record still trusts
    /// the tool at exactly `version` (`<digest>#e<epoch>`: state, definition
    /// digest — which covers both — and epoch). Reads only.
    /// Any mismatch is [`Error::NotAttempted`]: the caller must not send the
    /// call, and records what changed through its usual sync path.
    pub fn check_call(
        &self,
        server: &str,
        tool: &str,
        connection_identity: &Value,
        configured: Option<Option<&Value>>,
        version: &str,
    ) -> Result<()> {
        let refuse = |why: String| -> Result<()> { Err(Error::not_attempted(why)) };
        match configured {
            Some(None) => return refuse(format!("MCP 服务器 {server} 已不在当前配置中（或已停用）")),
            Some(Some(identity)) if server_part(identity) != server_part(connection_identity) => {
                return refuse(format!("MCP 服务器 {server} 的配置已变化，这条连接不再可用"))
            }
            _ => {}
        }
        match self.get(server, tool) {
            Err(e) => refuse(format!("无法读取工具信任记录：{e}")),
            Ok(None) => refuse(format!("MCP 工具 {server}/{tool} 没有经确认的信任记录")),
            Ok(Some(r)) if r.state != TrustState::Trusted => {
                refuse(format!("MCP 工具 {server}/{tool} 已停用待复核（{}）", r.reason))
            }
            Ok(Some(r)) if trusted_version(&r.trusted_digest, r.epoch) != version => {
                refuse(format!("MCP 工具 {server}/{tool} 的已确认版本已变化"))
            }
            Ok(Some(r)) if configured.flatten().is_some_and(|id| !made_under(&r.trusted_def, id, tool)) => {
                refuse(format!("你对 MCP 工具 {server}/{tool} 的只读声明已变化"))
            }
            Ok(Some(_)) => Ok(()),
        }
    }

    /// The user confirms the version they reviewed. `digest` must name the
    /// last-seen version (in full, or by at least its 12-character short
    /// form); anything else — including a version that changed again after
    /// the review — is refused. So is a confirmation the record changed
    /// under (withdrawn again, newly observed or confirmed by another
    /// process between this read and the write): it never overwrites that
    /// newer decision or its epoch.
    pub fn confirm(&self, server: &str, tool: &str, digest: &str, now: &Timestamp) -> Result<TrustRecord> {
        let Some(before) = self.get(server, tool)? else {
            return Err(Error::NotFound(format!("MCP tool {server}/{tool}")));
        };
        self.confirm_as_read(before, digest, now)
    }

    /// [`TrustStore::confirm`] from `before`, the record as the
    /// confirmation read it.
    fn confirm_as_read(&self, before: TrustRecord, digest: &str, now: &Timestamp) -> Result<TrustRecord> {
        let (server, tool) = (before.server.clone(), before.tool.clone());
        if before.state != TrustState::Held || before.observed_digest.is_empty() {
            return Err(Error::Invalid(format!(
                "MCP tool {server}/{tool} is {}, nothing to confirm",
                before.state.as_str()
            )));
        }
        let wanted = digest.trim();
        let full = before.observed_digest.as_str();
        let matches = wanted == full
            || (wanted.len() >= 12 && (full.strip_prefix(hatch_core::digest::DIGEST_PREFIX).unwrap_or(full).starts_with(wanted)));
        if !matches {
            return Err(Error::Invalid(format!(
                "MCP tool {server}/{tool}: the reviewed version {wanted} is not the current one ({}); review again",
                short(full)
            )));
        }
        let after = TrustRecord {
            state: TrustState::Trusted,
            reason: reason::CONFIRMED.into(),
            trusted_digest: before.observed_digest.clone(),
            trusted_def: before.observed_def.clone(),
            updated_at: *now,
            ..before.clone()
        };
        if !self.put_if_unchanged(&after, &before)? {
            return Err(Error::Invalid(format!(
                "MCP tool {server}/{tool} changed while it was being confirmed; review again"
            )));
        }
        self.db.audit(
            "user",
            "mcp_tool_confirmed",
            &format!(
                "{server}/{tool} {} → {}",
                if before.trusted_digest.is_empty() { "—" } else { short(&before.trusted_digest) },
                short(&after.trusted_digest)
            ),
        )?;
        Ok(after)
    }
}

/// Top-level fields that differ between two stored definitions, for review
/// output. Compares the server identity, the user's read-only declaration and
/// each field of the tool definition; values are shown whole by the caller.
pub fn changed_fields(old: &Value, new: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for part in ["server", "read_only"] {
        if old.get(part) != new.get(part) {
            out.push(part.to_string());
        }
    }
    let empty = serde_json::Map::new();
    let a = old.get("tool").and_then(Value::as_object).unwrap_or(&empty);
    let b = new.get("tool").and_then(Value::as_object).unwrap_or(&empty);
    let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    for k in keys {
        if a.get(k) != b.get(k) {
            out.push(format!("tool.{k}"));
        }
    }
    out
}

#[cfg(test)]
#[path = "../tests/unit/trust.rs"]
mod tests;
