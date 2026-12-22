//! T09: the one control operation a model has over its own proposals.
//!
//! A proposal is made by calling the tool that acts, as always. What
//! happens to it while it waits for the user (looking at it, replacing
//! it, withdrawing it) is the same for every tool, so there is one call
//! for it, [`PROPOSAL_TOOL`], not a set per connector. Declaring a separate
//! operation beside an existing one keeps its own marker
//! ([`crate::operation`]).
//!
//! The call is recognised in `dispatch_operation`, by its name alone, so a
//! direct call, one routed through a bridge and one replayed from a
//! recorded batch are handled by the same code. It is no registered tool:
//! it plans no action, needs no grant and reaches no executor. A connector
//! only ever sees the business arguments of the proposal itself.
//!
//! The model names a proposal, the version it saw and, to revise, the tool
//! and its complete new arguments. Everything that decides whether it may
//! (origin, turn, the identity of the request) comes from the
//! [`ToolContext`]; a field that tries to supply more is refused. The rules
//! are the queue's (`hatch_policy::proposals`, `hatch_policy::revisions`):
//! nothing here can run, approve or undo an action.
//!
//! Model-visible, so off until it has been validated with real models
//! ([`proposal_control_enabled`]). While off, the name is an unknown tool:
//! a call left in an old session's record changes nothing.

use super::revision::{cancel_pending, revise_pending, view_proposal, RevisionCall};
use super::DispatchResult;
use crate::dispatch_facts::{DispatchFacts, DispatchOutcome};
use crate::executors::ExecutorRegistry;
use crate::tool::{Registry, ToolContext};
use hatch_core::secrets::redact;
use hatch_core::time::to_rfc3339;
use hatch_core::{Error, Trust};
use hatch_llm::ToolSpec;
use hatch_policy::{
    redacted_payload, ActionClass, ApprovalStatus, CancelRefusal, Cancelled, Gatekeeper,
    ProposalView, Revised, RevisionRefusal,
};
use serde_json::{json, Value};

/// The control call's name. Reserved: it is the runtime's, never a tool's.
pub const PROPOSAL_TOOL: &str = "manage_proposal";

/// Environment switch for the control call.
pub const PROPOSAL_CONTROL_ENV: &str = "HATCH_PROPOSAL_CONTROL";

/// Whether the control call is offered and honoured. Off unless
/// `HATCH_PROPOSAL_CONTROL` is `1`, `on` or `true`.
pub fn proposal_control_enabled() -> bool {
    std::env::var(PROPOSAL_CONTROL_ENV).is_ok_and(|v| {
        matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true")
    })
}

/// Whether a call named `name` is the control call, while it is on.
pub fn is_control_call(name: &str) -> bool {
    name == PROPOSAL_TOOL && proposal_control_enabled()
}

/// What the model asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    View {
        approval_id: String,
    },
    Revise {
        approval_id: String,
        expected_version: i64,
        /// The tool that made the proposal, and its complete new arguments.
        tool: String,
        arguments: Value,
    },
    Cancel {
        approval_id: String,
        expected_version: i64,
    },
}

const FIELDS: [&str; 5] = ["action", "approval_id", "expected_version", "tool", "arguments"];

const USAGE: &str = "用法：{\"action\": \"view\", \"approval_id\": \"...\"}；\
{\"action\": \"cancel\", \"approval_id\": \"...\", \"expected_version\": 1}；\
{\"action\": \"revise\", \"approval_id\": \"...\", \"expected_version\": 1, \"tool\": \"原工具名\", \"arguments\": {完整的新参数}}";

/// Read a control call's arguments. Strict: a field it does not know is an
/// error, never ignored, so nothing the model adds (an origin, a turn, a
/// business argument in the wrong place) can seem to have been honoured.
pub fn parse(args: &Value) -> Result<Control, String> {
    let usage = |why: String| format!("{why}。{USAGE}");
    let fields = args.as_object().ok_or_else(|| usage("参数必须是对象".into()))?;
    if let Some(extra) = fields.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return Err(usage(format!("不认识的字段 `{extra}`")));
    }
    let text = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| usage(format!("缺少文本字段 `{key}`")))
    };
    let version = || {
        fields
            .get("expected_version")
            .and_then(Value::as_i64)
            .filter(|v| *v >= 1)
            .ok_or_else(|| usage("缺少 `expected_version`（你看到的版本号，从 1 开始的整数）".into()))
    };
    let action = text("action")?;
    if action != "revise" && (fields.contains_key("tool") || fields.contains_key("arguments")) {
        return Err(usage("只有 revise 才带 `tool` 和 `arguments`".into()));
    }
    match action.as_str() {
        "view" => Ok(Control::View { approval_id: text("approval_id")? }),
        "cancel" => Ok(Control::Cancel {
            approval_id: text("approval_id")?,
            expected_version: version()?,
        }),
        "revise" => Ok(Control::Revise {
            approval_id: text("approval_id")?,
            expected_version: version()?,
            tool: text("tool")?,
            arguments: fields
                .get("arguments")
                .filter(|a| a.is_object())
                .cloned()
                .ok_or_else(|| usage("`arguments` 必须是该工具完整的新参数对象".into()))?,
        }),
        other => Err(usage(format!("不认识的 action `{other}`"))),
    }
}

/// The tool and complete new arguments a control call would propose with,
/// when it is a revision. A caller that judges proposals before they are
/// made (a skill allowlist, a bound plan, a check of the arguments) judges
/// these, as it would a direct call to that tool.
pub fn revised_call(name: &str, args: &Value) -> Option<(String, Value)> {
    if !is_control_call(name) {
        return None;
    }
    match parse(args) {
        Ok(Control::Revise { tool, arguments, .. }) => Some((tool, arguments)),
        _ => None,
    }
}

/// The definition offered to the model.
pub fn tool_spec() -> ToolSpec {
    let mut description = String::from(
        "View, revise or cancel one proposal of this conversation, by its approval id. It never runs, approves or undoes an action.\n\
         - view: its full content, version, status, and what each version changed.\n\
         - revise: when the user changes a proposal made earlier in this same turn, replace it here instead of calling its tool again beside it. Give the tool that made it and the complete new arguments, not only the changed ones. The new version waits for approval and the old one becomes void.\n\
         - cancel: withdraw a proposal still waiting for approval that the user no longer wants.\n\
         A proposal from an earlier turn, or one whose revision is refused as not revisable, is changed by cancelling it and then proposing the new content with its tool. \
         Only touch the proposal the user means: others stay as they are, however similar their time, title or quantity. If it is not clear which one is meant, view the candidates first, then ask the user.",
    );
    if crate::operation::separate_operations_enabled() {
        description.push_str(&format!(
            "\nWhen the user explicitly wants another, separate action identical to one already proposed, do not revise: call its tool again with \"{}\": \"<that approval id>\" added to the arguments.",
            crate::operation::SEPARATE_FROM_ARG
        ));
    }
    ToolSpec {
        name: PROPOSAL_TOOL.into(),
        description,
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {"type": "string", "enum": ["view", "revise", "cancel"]},
                "approval_id": {"type": "string", "description": "the approval id returned when it was proposed"},
                "expected_version": {"type": "integer", "minimum": 1, "description": "revise and cancel: the version you last saw; 1 for a proposal never revised"},
                "tool": {"type": "string", "description": "revise only: exact name of the tool that made the proposal"},
                "arguments": {"type": "object", "additionalProperties": true, "description": "revise only: the complete new arguments, per that tool's input schema"}
            },
            "required": ["action", "approval_id"]
        }),
    }
}

fn reply(content: String, approval_id: Option<String>) -> DispatchResult {
    DispatchResult { content, trust: Trust::System, approval_id, widget: None, image: None }
}

/// A control call that changed nothing.
fn refused(code: &str, why: impl std::fmt::Display) -> (DispatchResult, DispatchFacts) {
    (
        reply(format!("ERROR: [{code}] {why}"), None),
        DispatchFacts::not_executed(None, Some(code.to_string())),
    )
}

fn failed(e: &Error) -> (DispatchResult, DispatchFacts) {
    refused(e.kind(), format!("{e}。没有改动任何提议"))
}

fn unknown() -> (DispatchResult, DispatchFacts) {
    refused("unknown", "本会话没有这项提议。核对审批 ID，不要猜测；没有改动任何提议")
}

/// A proposal as the model reads it. The execution receipt is left out: it
/// can carry a third party's words, and `approval_status` returns it with
/// the trust it deserves.
fn render(v: &ProposalView) -> String {
    let a = &v.approval;
    let payload = redacted_payload(&a.payload);
    let versions: Vec<Value> = v
        .versions
        .iter()
        .map(|x| {
            json!({
                "id": x.id,
                "version": x.version,
                "status": x.status.as_str(),
                "outcome": x.outcome,
                "cancelled": x.cancelled,
                "changes": x.changes,
            })
        })
        .collect();
    let mut out = json!({
        "id": a.id,
        "kind": a.kind,
        "title": redact(&a.title),
        "status": a.status.as_str(),
        "outcome": v.outcome,
        "version": v.version,
        "latest_id": v.latest_id,
        "cancelled": v.cancelled.is_some(),
        "expires_at": to_rfc3339(&a.expires_at),
        "content": payload,
        "content_intact": v.payload_intact,
        "versions": versions,
    });
    if payload != a.payload {
        out["content_redacted"] =
            json!("secrets were removed from content; do not copy those parts into a revision");
    }
    out.to_string()
}

const CHANGE_BY_CANCELLING: &str =
    "用户明确要改时：先用 cancel 取消原提议，再用对应工具提交新内容；若取消后新提议没有提交成功，如实告诉用户现在没有待审提议";

fn why_not_revised(why: &RevisionRefusal) -> String {
    let text: String = match why {
        RevisionRefusal::Unknown => "本会话没有这项提议。核对审批 ID，不要猜测".into(),
        RevisionRefusal::OtherTurn => {
            format!("它是此前一轮提交的，不能原地修订。{CHANGE_BY_CANCELLING}")
        }
        RevisionRefusal::Stale { latest } => {
            format!("你看到的不是最新版本，最新是第 {latest} 版。先用 view 查看最新内容，再决定是否修订")
        }
        RevisionRefusal::NotPending(s) => format!(
            "它的状态已是 {}，不再待审，不能修订。向用户说明当前状态；已经执行的动作要更正，只能另提新的动作",
            s.as_str()
        ),
        RevisionRefusal::Expired => "它已过期。用户仍需要时，用对应工具重新提交".into(),
        RevisionRefusal::Attempted => {
            "它已有执行记录，可能已经生效。先核对实际结果，不能靠修订抹掉".into()
        }
        RevisionRefusal::Bound => {
            "它属于已批准计划的步骤或后台任务。改动内容须先由用户重新确认计划或编辑任务".into()
        }
        RevisionRefusal::DifferentAction => format!(
            "新内容不是同一个动作（类型或作用对象不同），不能当作它的修订。若本来就是另一件事，直接用对应工具单独提交，原提议保留；{CHANGE_BY_CANCELLING}"
        ),
        RevisionRefusal::Damaged => "它保存的内容与提交时不一致，保留待人工核对".into(),
        RevisionRefusal::Unchanged => "新内容与原提议相同，原提议仍在等待确认".into(),
        RevisionRefusal::Unsettled => {
            "相同动作正在别处执行或结果未知。先请用户核对结果，在此之前不能再提".into()
        }
        RevisionRefusal::InvalidArguments(m) => {
            format!("新参数不符合该工具的参数说明：{m}。补全为完整的新参数后重试")
        }
        RevisionRefusal::KeyTaken => {
            "相同内容已在另一项审批中提交过，不能占用它。向用户说明现有提议的状态".into()
        }
        RevisionRefusal::RequestReused => "这次请求与之前的修订冲突。先用 view 查看最新内容".into(),
        RevisionRefusal::Denied(m) => format!("新内容未通过检查：{m}"),
        RevisionRefusal::NotRevisable(m) => {
            format!("这项提议不支持原地修订（{m}）。{CHANGE_BY_CANCELLING}")
        }
    };
    format!("{text}。原提议未改动，也没有执行任何动作")
}

fn why_not_cancelled(why: &CancelRefusal) -> String {
    let text: String = match why {
        CancelRefusal::Unknown => "本会话没有这项提议。核对审批 ID，不要猜测".into(),
        CancelRefusal::Stale { latest } => {
            format!("你看到的不是最新版本，最新是第 {latest} 版。先用 view 查看最新内容，再决定是否取消")
        }
        CancelRefusal::NotPending(s) => format!(
            "它的状态已是 {}，不再待审。取消不能撤销已经决定或执行的动作，向用户说明当前状态",
            s.as_str()
        ),
        CancelRefusal::Expired => "它已过期，不会再执行，无需取消".into(),
        CancelRefusal::Attempted => "它已有执行记录，可能已经生效。先核对实际结果".into(),
        CancelRefusal::TaskBound => "后台任务正在等待它。请用户编辑或取消那个任务".into(),
        CancelRefusal::PlanApproval => "它是整份计划的审批。请用户批准、拒绝或编辑计划".into(),
    };
    format!("{text}。没有改动任何提议")
}

fn view(ctx: &ToolContext, id: &str) -> (DispatchResult, DispatchFacts) {
    match view_proposal(ctx, id) {
        Ok(Some(v)) => {
            (reply(render(&v), None), DispatchFacts::controlled(Some(ActionClass::ReadPersonal)))
        }
        Ok(None) => unknown(),
        Err(e) => failed(&e),
    }
}

fn cancel(ctx: &ToolContext, id: &str, expected_version: i64) -> (DispatchResult, DispatchFacts) {
    let what = match cancel_pending(ctx, id, expected_version) {
        Ok(Cancelled::Done) => "已取消",
        Ok(Cancelled::Already) => "此前已取消",
        Ok(Cancelled::Refused(why)) => return refused(why.code(), why_not_cancelled(&why)),
        Err(e) => return failed(&e),
    };
    (
        reply(
            format!(
                "{what}提议 {id}（第 {expected_version} 版）：它从未执行，也不会再被批准或执行。\
                 其他提议不受影响。相同内容再次调用不会自动重新提交。"
            ),
            None,
        ),
        DispatchFacts::controlled(None),
    )
}

/// The runtime's identity for a revision. Within a turn one version has at
/// most one successor, so what the request says is what it is: the same
/// revision repeated, or replayed after a restart, finds the version it
/// already made, whatever id the model gave the call.
fn request_id(ctx: &ToolContext, id: &str, version: i64, tool: &str, arguments: &Value) -> String {
    hatch_core::ids::digest(&[
        "manage_proposal",
        &ctx.turn_id,
        id,
        &version.to_string(),
        tool,
        &hatch_core::digest::canonical_json(arguments),
    ])
}

fn revise(
    reg: &Registry,
    executors: &ExecutorRegistry,
    gate: &Gatekeeper,
    ctx: &ToolContext,
    call: &RevisionCall,
) -> (DispatchResult, DispatchFacts) {
    // Asked first so that a proposal the caller does not own costs nothing
    // and tells nothing; the queue checks it again when it writes.
    match view_proposal(ctx, call.approval_id) {
        Ok(Some(_)) => {}
        Ok(None) => return unknown(),
        Err(e) => return failed(&e),
    }
    let (id, version, replayed) = match revise_pending(reg, executors, gate, ctx, call) {
        Ok(Revised::Created { id, version, .. }) => (id, version, false),
        Ok(Revised::Replayed { id, version, .. }) => (id, version, true),
        Ok(Revised::Refused(why)) => return refused(why.code(), why_not_revised(&why)),
        Err(e) => return failed(&e),
    };
    // The revision is committed: from here on nothing may report that it
    // was not, so an unreadable view only costs the details.
    let now = view_proposal(ctx, &id).ok().flatten();
    let status = now.as_ref().map_or(ApprovalStatus::Pending, |v| v.approval.status);
    let base = DispatchFacts {
        approval_id: Some(id.clone()),
        existed: replayed,
        ..DispatchFacts::not_executed(now.as_ref().map(|v| v.approval.class), None)
    };
    if status != ApprovalStatus::Pending {
        let uncertain = now.as_ref().is_some_and(|v| v.outcome == "uncertain");
        return (
            reply(
                format!(
                    "这次修订此前已完成：{} 已修订为 {id}（第 {version} 版），它现在的状态是 {}。没有重复修订或执行。{}",
                    call.approval_id,
                    status.as_str(),
                    if uncertain { "它的结果未确认，先对账，不得宣称成功或重试。" } else { "" }
                ),
                Some(id),
            ),
            DispatchFacts {
                outcome: DispatchOutcome::AlreadyHandled(status),
                error_kind: uncertain.then(|| "unknown_outcome".into()),
                ..base
            },
        );
    }
    let changes = now
        .as_ref()
        .and_then(|v| v.versions.iter().find(|x| x.id == id))
        .and_then(|x| x.changes.as_ref())
        .and_then(|c| serde_json::to_string(c).ok())
        .map(|c| format!("变更：{c}。"))
        .unwrap_or_default();
    (
        reply(
            format!(
                "{}提议 {} 修订为 {id}（第 {version} 版），等待用户确认，尚未执行；旧版本已作废。{changes}\
                 回复用户时只报 {id} 这一项，可用 `hatch approvals show {id}` 查看并批准。",
                if replayed { "此前已把" } else { "已把" },
                call.approval_id,
            ),
            Some(id),
        ),
        DispatchFacts { outcome: DispatchOutcome::PendingApproval, ..base },
    )
}

/// Carry out one control call in the scope of `ctx`.
pub(super) fn run(
    reg: &Registry,
    executors: &ExecutorRegistry,
    gate: &Gatekeeper,
    ctx: &ToolContext,
    arguments: &Value,
) -> (DispatchResult, DispatchFacts) {
    match parse(arguments) {
        Err(why) => refused("invalid", why),
        Ok(Control::View { approval_id }) => view(ctx, &approval_id),
        Ok(Control::Cancel { approval_id, expected_version }) => {
            cancel(ctx, &approval_id, expected_version)
        }
        Ok(Control::Revise { approval_id, expected_version, tool, arguments }) => {
            let request_id = request_id(ctx, &approval_id, expected_version, &tool, &arguments);
            revise(
                reg,
                executors,
                gate,
                ctx,
                &RevisionCall {
                    approval_id: &approval_id,
                    expected_version,
                    request_id: &request_id,
                    tool: &tool,
                    arguments: &arguments,
                },
            )
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/dispatch/control.rs"]
mod tests;
