//! The gatekeeper: decides Allow / RequireApproval / Deny for every action.
//!
//! The decision is a pure function of the configured autonomy, the request and
//! the active grants. Rules, in order:
//!
//! 0. A tool the user's configuration forbids → **Deny**, whatever grants say.
//! 1. Carrying a `Secret` label → **Deny**.
//! 2. Autonomy `Suggest` (payments by default and by ceiling) → **Deny** (suggest only).
//! 3. Collect approval reasons:
//!    * autonomy below `ActNotify` (irreversible classes by default);
//!    * **taint rule** — irreversible actions (send, payment, delete,
//!      command, browser submit) while the context holds untrusted content;
//!    * **flow rule** — new recipients, or sensitive labels leaving the boundary.
//! 4. No reasons → **Allow**. Otherwise a matching grant may waive the default,
//!    the new-recipient reason (its patterns name them) and — only with
//!    `allow_when_tainted` — the taint reason (never for `exec_command`).
//!    Sensitive-data reasons are never waived by a grant.
//!    A grant bound to another version of the policy or of the tool
//!    ([`ActionRequest::versions`]) waives nothing (see [`crate::grants`]).
//! 5. A **scoped** gatekeeper (scheduled jobs) additionally requires approval
//!    for every taint-gated class outside its scope; grants cannot waive that,
//!    so a job's scope can only narrow what the user's policy allows.
//!
//! Moses <moseshu25@gmail.com>

use crate::action::{ActionClass, Autonomy, DataLabel};
use crate::grants::{tool_subject, third_party_pattern_matches, valid_third_party_pattern, Grant, POLICY_SUBJECT};
use hatch_core::time::Timestamp;
use hatch_core::{Error, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize)]
pub struct PolicyConfig {
    autonomy: BTreeMap<ActionClass, Autonomy>,
    /// See [`PolicyConfig::forbid`].
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    forbidden: BTreeSet<String>,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        PolicyConfig {
            autonomy: ActionClass::ALL.into_iter().map(|c| (c, c.default_autonomy())).collect(),
            forbidden: BTreeSet::new(),
        }
    }
}

impl PolicyConfig {
    pub fn level(&self, c: ActionClass) -> Autonomy {
        self.autonomy.get(&c).copied().unwrap_or(c.default_autonomy())
    }

    /// Version of this configuration: changes whenever any class's
    /// autonomy (or the policy code's version) changes. Grants bind to it.
    /// What is forbidden is left out: it outranks every grant, and forbidding
    /// one tool is no reason to void the grants of the others.
    pub fn version(&self) -> String {
        hatch_core::digest::version_digest(
            "hatch.policy",
            &serde_json::json!({"code": crate::POLICY_VERSION, "autonomy": self.autonomy}),
        )
    }

    /// Set a level, clamped to the class ceiling. Returns the effective level.
    pub fn set(&mut self, c: ActionClass, level: Autonomy) -> Autonomy {
        let eff = level.min(c.autonomy_ceiling());
        self.autonomy.insert(c, eff);
        eff
    }

    /// Never offer, propose or run these third-party tools: one MCP tool
    /// (`mcp:<server>/<tool>`), a server's (`mcp:<server>/*`), or one
    /// connector operation by its tool name (`connector_<name>_<op>`).
    ///
    /// Only the user's configuration says so. A tool's own description never
    /// does, neither to forbid it nor to lift this. Built-in tools are set by
    /// class, with [`PolicyConfig::set`].
    pub fn forbid(&mut self, tool: &str) -> Result<()> {
        let connector = tool.strip_prefix("connector_").is_some_and(|rest| {
            !rest.is_empty() && !rest.contains(|c: char| c.is_whitespace() || c == '*')
        });
        if tool.trim() != tool || tool == "*" || !(connector || valid_third_party_pattern(tool)) {
            return Err(Error::Invalid(format!(
                "`{tool}` names no third-party tool: use mcp:<server>/<tool>, mcp:<server>/* or connector_<name>_<op>"
            )));
        }
        self.forbidden.insert(tool.to_string());
        Ok(())
    }

    /// Whether the tool with this [`tool_subject`] is forbidden.
    pub fn forbids(&self, subject: &str) -> bool {
        self.forbidden.iter().any(|f| {
            subject.strip_prefix("tool:").is_some_and(|tool| f == tool || third_party_pattern_matches(f, tool))
        })
    }
}

/// Everything the gate needs to know about a proposed action.
#[derive(Clone, Debug, Default)]
pub struct ActionRequest {
    pub class: Option<ActionClass>,
    pub summary: String,
    pub recipients: Vec<String>,
    /// Recipients that have no people page (computed by the caller from memory).
    pub unknown_recipients: Vec<String>,
    pub labels: Vec<DataLabel>,
    /// The context that produced this action contains untrusted content.
    pub tainted: bool,
    /// Versions of what the user would be consenting to, by subject
    /// (`tool:<name>` → digest of its definition). The gatekeeper adds the
    /// policy version itself; see [`Gatekeeper::versions_for`].
    pub versions: BTreeMap<String, String>,
}

impl ActionRequest {
    pub fn new(class: ActionClass, summary: impl Into<String>) -> Self {
        ActionRequest { class: Some(class), summary: summary.into(), ..Default::default() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    Allow { notify: bool, grant: Option<String> },
    RequireApproval { reasons: Vec<String> },
    Deny { reason: String },
}

#[derive(Clone, Debug, PartialEq)]
enum Reason {
    Default(ActionClass),
    Tainted,
    NewRecipients(Vec<String>),
    Sensitive(Vec<DataLabel>),
    OutOfScope(ActionClass),
}

impl Reason {
    fn text(&self) -> String {
        match self {
            Reason::Default(c) => format!("{} 默认需要用户确认（{:?}）", c.as_str(), c.reversibility()),
            Reason::Tainted => "本回合读过外部不可信内容（来信、网页或文件），此动作必须由你确认".into(),
            Reason::NewRecipients(r) => format!("收件人不在联系人中：{}", r.join(", ")),
            Reason::Sensitive(l) => format!("将向外发送敏感数据：{l:?}"),
            Reason::OutOfScope(c) => format!("定时任务的授权范围不包含 {}，必须由你确认", c.as_str()),
        }
    }
}

pub struct Gatekeeper {
    pub config: PolicyConfig,
    /// `Some` for scheduled jobs: taint-gated classes outside it always need approval.
    pub scope: Option<Vec<ActionClass>>,
}

impl Gatekeeper {
    pub fn new(config: PolicyConfig) -> Self {
        Gatekeeper { config, scope: None }
    }

    /// A gatekeeper for unattended runs: same policy, narrowed to `scope`.
    pub fn scoped(config: PolicyConfig, scope: Vec<ActionClass>) -> Self {
        Gatekeeper { config, scope: Some(scope) }
    }

    /// The versions a grant used for `req` binds to: the request's own
    /// subjects plus this gatekeeper's policy version.
    pub fn versions_for(&self, req: &ActionRequest) -> BTreeMap<String, String> {
        let mut versions = req.versions.clone();
        versions.insert(POLICY_SUBJECT.to_string(), self.config.version());
        versions
    }

    pub fn evaluate(&self, req: &ActionRequest, grants: &[Grant], now: &Timestamp) -> Decision {
        let Some(class) = req.class else {
            return Decision::Deny { reason: "action has no class".into() };
        };
        let named = class == ActionClass::ThirdPartyCall
            && req.recipients.iter().any(|target| self.config.forbids(&tool_subject(target)));
        if named || req.versions.keys().any(|subject| self.config.forbids(subject)) {
            return Decision::Deny { reason: "该工具已被配置禁止使用".into() };
        }
        if req.labels.contains(&DataLabel::Secret) {
            return Decision::Deny { reason: "包含密码/验证码等秘密信息，禁止外发或存储".into() };
        }
        let level = self.config.level(class);
        if level == Autonomy::Suggest {
            return Decision::Deny { reason: format!("{} 只能由助手提出建议，必须由你本人执行", class.as_str()) };
        }
        let mut reasons = Vec::new();
        if level < Autonomy::ActNotify {
            reasons.push(Reason::Default(class));
        }
        if req.tainted && class.taint_gated() {
            reasons.push(Reason::Tainted);
        }
        if let Some(scope) = &self.scope {
            if class.taint_gated() && !scope.contains(&class) {
                reasons.push(Reason::OutOfScope(class));
            }
        }
        if class == ActionClass::SendMessage {
            if !req.unknown_recipients.is_empty() {
                reasons.push(Reason::NewRecipients(req.unknown_recipients.clone()));
            }
            let sensitive: Vec<DataLabel> = req
                .labels
                .iter()
                .copied()
                .filter(|l| matches!(l, DataLabel::CalendarDetails | DataLabel::OtherPeoplesMessages | DataLabel::MemoryPrivate))
                .collect();
            if !sensitive.is_empty() {
                reasons.push(Reason::Sensitive(sensitive));
            }
        }
        if reasons.is_empty() {
            return Decision::Allow { notify: level == Autonomy::ActNotify, grant: None };
        }
        let versions = self.versions_for(req);
        for g in grants.iter().filter(|g| {
            g.class == class
                && g.is_active(now)
                && g.covers(&req.recipients)
                && g.covers_versions(&versions)
                && g.version_conflicts(&versions).is_empty()
        }) {
            let waived = reasons.iter().all(|r| match r {
                Reason::Default(_) | Reason::NewRecipients(_) => true,
                // Commands planned from untrusted content always go to the user.
                Reason::Tainted => g.allow_when_tainted && class != ActionClass::ExecCommand,
                Reason::Sensitive(_) | Reason::OutOfScope(_) => false,
            });
            if waived {
                return Decision::Allow { notify: true, grant: Some(g.id.clone()) };
            }
        }
        Decision::RequireApproval { reasons: reasons.iter().map(Reason::text).collect() }
    }
}

#[cfg(test)]
#[path = "../tests/unit/gate.rs"]
mod tests;
