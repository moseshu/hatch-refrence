//! Parent ↔ child process protocol for sub-agents.
//!
//! Transport: a Unix socket ([`tokio::net::UnixListener`], see
//! [`super::spawn`]). The parent binds `<scratch>/subagent.sock` (0600)
//! and spawns the child with `HATCH_SUBAGENT_SOCKET` set; the child
//! connects, the parent writes one JSON line (a [`ProcessTask`]), and
//! the child writes JSONL events back over the same socket. After the
//! task line the parent may also write [`ParentMsg`] steer lines; the
//! child queues them and applies them at its next step boundary:
//!
//! ```text
//! {"type":"progress","kind":"tool_call","detail":"fs_list ."}   // forwarded
//! {"type":"result","status":"completed","answer":"…",…}          // exactly one, last
//! ```
//!
//! The child watches the socket for EOF on a watchdog thread: the parent
//! keeps the connection open for the whole run, so a parent that dies
//! closes the socket and the child exits (130) instead of becoming an
//! orphan.
//!
//! Exit code 0 means "a result event was written" (even when the turn
//! itself failed — the failure is in the event). A non-zero exit without a
//! result event means the child died; the parent reports that as a failure.
//! Nothing but JSONL goes over the socket; diagnostics go to stderr.
//!
//! The child never touches the shared database: it works in a scratch
//! directory (`scratch_dir`, owned by the parent) with its own database
//! file. Approvals it queued and grants it consumed come back inside the
//! result event, and the parent replays them into the shared database.
//! A write it is allowed to make without asking the user is first admitted
//! there, so what is open in the conversation is known to both sides:
//!
//! ```text
//! child  {"type":"admit","approval":{…}}
//! parent {"type":"admission","key":"…","refused":null}
//! child  {"type":"ended","approval":{…}}
//! ```

use hatch_policy::WritePlace;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Env var the parent sets on the child with the socket path.
pub const SOCKET_ENV: &str = "HATCH_SUBAGENT_SOCKET";

/// One approval, as the child saw it, for the parent to replay.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalWire {
    pub idempotency_key: String,
    pub kind: String,
    pub class: String,
    pub title: String,
    pub preview: String,
    pub payload: serde_json::Value,
    pub reasons: Vec<String>,
    pub origin: String,
    /// RFC 3339, as stored by the child.
    pub created_at: String,
    pub expires_at: String,
    /// `pending` | `approved` | `executed` | `failed` | …
    pub status: String,
    /// The executor's result (receipt) when the child executed the
    /// approval; empty otherwise. The parent replays it into its own
    /// ledger so completion verification can read the effect back.
    #[serde(default)]
    pub result: String,
    /// The child's ledger on it: `in_progress` | `done` | `reported_error` |
    /// `failed`; empty when it was never attempted (or from older children).
    #[serde(default)]
    pub ledger: String,
    #[serde(default)]
    pub note: String,
    /// Where it writes; `None` for a read.
    #[serde(default)]
    pub place: Option<WritePlace>,
}

/// A standing grant, as the parent seeded it, for the child to use.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GrantWire {
    /// The parent's grant id; the child seeds its copy under the same id
    /// and reports uses by it.
    #[serde(default)]
    pub id: String,
    pub class: String,
    pub recipients: Vec<String>,
    pub max_uses: Option<i64>,
    pub allow_when_tainted: bool,
    /// RFC 3339, or `None` for no expiry.
    pub expires_at: Option<String>,
    pub note: String,
    /// Versions the parent's grant is bound to; the child seeds them so a
    /// changed policy or tool cannot reuse the parent's consent.
    #[serde(default)]
    pub bindings: std::collections::BTreeMap<String, String>,
    /// Uses the parent lent the child out of a limited grant
    /// (`GrantStore::reserve`); `max_uses` equals it. `None` for an
    /// unlimited grant. Parent-side bookkeeping, ignored by the child.
    #[serde(default)]
    pub reserved: Option<i64>,
}

/// A grant the child used, identified by content (child-side grant ids are
/// random and meaningless to the parent).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConsumedGrant {
    /// The parent's grant id ([`GrantWire::id`]); empty from older children.
    #[serde(default)]
    pub id: String,
    pub class: String,
    pub recipients: Vec<String>,
    pub note: String,
    pub uses: i64,
    /// Versions the child's copy ended up bound to, replayed onto the
    /// parent's grant.
    #[serde(default)]
    pub bindings: std::collections::BTreeMap<String, String>,
}

/// Everything a child process needs to run one delegated task.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProcessTask {
    pub run_id: String,
    pub agent_type: String,
    pub task: String,
    /// Type instructions (appended to the sub-agent role text).
    pub instructions: String,
    pub max_steps: usize,
    pub depth: usize,
    pub max_depth: usize,
    pub max_parallel: usize,
    pub max_tasks: usize,
    /// Top-level chat session id.
    pub session: String,
    /// `session:<id>` or `subagent:<id>` of the delegating agent.
    pub parent_ref: String,
    pub tainted: bool,
    pub origin: String,
    pub user_name: String,
    pub user_email: String,
    /// Timezone name, e.g. `Asia/Shanghai`.
    pub tz: String,
    /// Workload name, e.g. `main`.
    pub workload: String,
    /// Tool names the child may offer (already narrowed by the parent).
    pub tools: Vec<String>,
    /// Recalled memory lines, already formatted (`[id] text（来源 …）`).
    pub memory_context: Vec<String>,
    /// Active skill bodies, as context layers.
    pub skills: Vec<String>,
    /// Configuration directory required by the production child.
    pub home: Option<PathBuf>,
    /// Workspace dir for the child's file/shell tools.
    pub workspace: Option<PathBuf>,
    /// Scratch dir owned by the parent (child database, outbox, …).
    pub scratch_dir: PathBuf,
    pub timeout_secs: u64,
    /// Standing grants active in the parent, seeded into the child's db.
    pub grants: Vec<GrantWire>,
    /// Versions (`Tool::version`) of the tools the parent offers, by name.
    /// The child has its own scratch database and no record of which
    /// third-party tool versions the user confirmed, so it offers such a
    /// tool only at the version the parent offers it. Empty from an older
    /// parent: the child then offers none.
    #[serde(default)]
    pub tool_versions: std::collections::BTreeMap<String, String>,
}

/// One line the child writes to stdout.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChildEvent {
    Progress { kind: String, detail: String },
    /// It is about to make this write and waits for [`ParentMsg::Admission`].
    Admit { approval: ApprovalWire },
    /// How a write it asked to make ended.
    Ended { approval: ApprovalWire },
    Result(ChildResult),
}

/// One line the parent writes to a running child after the task line.
/// Steering is queued, never preemptive: the child reads these lines
/// on its reader thread and injects them into its context at the next
/// step boundary. Unknown lines are ignored by the child, so newer
/// parents can add variants without breaking older children.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ParentMsg {
    /// A supplementary instruction from the delegating agent.
    Steer { text: String },
    /// The answer to [`ChildEvent::Admit`] of this idempotency key: why the
    /// write may not be made, or nothing when it may.
    Admission { key: String, refused: Option<String> },
}

/// The final report of a child run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChildResult {
    /// `completed` | `failed` | `cancelled`.
    pub status: String,
    pub error: String,
    pub answer: Option<String>,
    pub steps: usize,
    pub model_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tainted: bool,
    pub approvals: Vec<ApprovalWire>,
    pub consumed_grants: Vec<ConsumedGrant>,
    /// `consumed_grants` was read from the child's own grant records, so it
    /// is complete — on every path, including failures. `false` (or absent,
    /// from older children) means nobody knows what was used.
    #[serde(default)]
    pub grants_reported: bool,
    /// Tool names the parent allowed but the child could not offer.
    pub unavailable_tools: Vec<String>,
}

/// What the parent takes from a child process run.
#[derive(Clone, Debug)]
pub struct ProcessOutcome {
    pub status: crate::subagent::RunStatus,
    pub error: String,
    pub answer: Option<String>,
    pub steps: usize,
    pub model_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub tainted: bool,
    pub approvals: Vec<ApprovalWire>,
    pub consumed_grants: Vec<ConsumedGrant>,
    pub unavailable_tools: Vec<String>,
    /// The child's report carried a complete record of the grant uses it
    /// made ([`ChildResult::grants_reported`]). When false (crash, timeout,
    /// kill, or a report whose records could not be read) nobody knows what
    /// the child used, so lent uses stay spent.
    pub reported: bool,
}

#[cfg(test)]
#[path = "../../tests/unit/subagent/process.rs"]
mod tests;
