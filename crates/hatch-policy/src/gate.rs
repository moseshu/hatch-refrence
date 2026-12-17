//! The gatekeeper: decides Allow / RequireApproval / Deny for every action.
//!
//! The decision is a pure function of the configured autonomy, the request and
//! the active grants. Rules, in order:
//!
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
use crate::grants::{Grant, POLICY_SUBJECT};
use hatch_core::time::Timestamp;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize)]
pub struct PolicyConfig {
    autonomy: BTreeMap<ActionClass, Autonomy>,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        PolicyConfig { autonomy: ActionClass::ALL.into_iter().map(|c| (c, c.default_autonomy())).collect() }
    }
}

impl PolicyConfig {
    pub fn level(&self, c: ActionClass) -> Autonomy {
        self.autonomy.get(&c).copied().unwrap_or(c.default_autonomy())
    }

    /// Version of this configuration: changes whenever any class's
    /// autonomy (or the policy code's version) changes. Grants bind to it.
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
mod tests {
    use super::*;

    fn grant(tainted_ok: bool) -> Grant {
        Grant {
            id: "g1".into(),
            class: ActionClass::SendMessage,
            recipients: vec!["*@corp.com".into()],
            max_uses: None,
            used: 0,
            allow_when_tainted: tainted_ok,
            expires_at: None,
            created_at: hatch_core::time::now(),
            revoked: false,
            note: String::new(),
            bindings: BTreeMap::new(),
        }
    }

    fn send(to: &str) -> ActionRequest {
        ActionRequest { recipients: vec![to.into()], ..ActionRequest::new(ActionClass::SendMessage, "reply") }
    }

    #[test]
    fn reads_allowed_sends_need_approval_payments_denied() {
        let g = Gatekeeper::new(PolicyConfig::default());
        let now = hatch_core::time::now();
        assert_eq!(
            g.evaluate(&ActionRequest::new(ActionClass::ReadPersonal, "r"), &[], &now),
            Decision::Allow { notify: false, grant: None }
        );
        assert!(matches!(g.evaluate(&send("a@corp.com"), &[], &now), Decision::RequireApproval { .. }));
        assert!(matches!(g.evaluate(&ActionRequest::new(ActionClass::Payment, "pay"), &[], &now), Decision::Deny { .. }));
    }

    #[test]
    fn secret_label_is_denied_even_with_grant() {
        let g = Gatekeeper::new(PolicyConfig::default());
        let mut r = send("a@corp.com");
        r.labels.push(DataLabel::Secret);
        assert!(matches!(g.evaluate(&r, &[grant(true)], &hatch_core::time::now()), Decision::Deny { .. }));
    }

    #[test]
    fn grants_waive_default_but_not_taint_unless_opted_in() {
        let g = Gatekeeper::new(PolicyConfig::default());
        let now = hatch_core::time::now();
        assert_eq!(
            g.evaluate(&send("a@corp.com"), &[grant(false)], &now),
            Decision::Allow { notify: true, grant: Some("g1".into()) }
        );
        let mut tainted = send("a@corp.com");
        tainted.tainted = true;
        assert!(matches!(g.evaluate(&tainted, &[grant(false)], &now), Decision::RequireApproval { .. }));
        assert!(matches!(g.evaluate(&tainted, &[grant(true)], &now), Decision::Allow { .. }));
        // Grant does not cover an outside domain.
        assert!(matches!(g.evaluate(&send("x@evil.example"), &[grant(true)], &now), Decision::RequireApproval { .. }));
    }

    #[test]
    fn flow_rules_survive_raised_autonomy() {
        let mut cfg = PolicyConfig::default();
        // Ceiling clamps irreversible sends to Draft.
        assert_eq!(cfg.set(ActionClass::SendMessage, Autonomy::Silent), Autonomy::Draft);
        assert_eq!(cfg.set(ActionClass::WriteCalendar, Autonomy::ActNotify), Autonomy::ActNotify);
        let g = Gatekeeper::new(cfg);
        let now = hatch_core::time::now();
        let mut r = ActionRequest::new(ActionClass::WriteCalendar, "add event");
        assert_eq!(g.evaluate(&r, &[], &now), Decision::Allow { notify: true, grant: None });
        // Taint rule is Muse-style: compensable actions do not escalate.
        r.tainted = true;
        assert_eq!(g.evaluate(&r, &[], &now), Decision::Allow { notify: true, grant: None });
        let mut s = send("new@corp.com");
        s.unknown_recipients = vec!["new@corp.com".into()];
        s.labels = vec![DataLabel::CalendarDetails];
        let Decision::RequireApproval { reasons } = g.evaluate(&s, &[grant(true)], &now) else { panic!() };
        assert_eq!(reasons.len(), 3);
    }

    #[test]
    fn commands_from_tainted_context_always_need_the_user() {
        let g = Gatekeeper::new(PolicyConfig::default());
        let now = hatch_core::time::now();
        let mut grant = grant(true);
        grant.class = ActionClass::ExecCommand;
        grant.recipients = vec!["cargo test*".into()];
        let mut r = ActionRequest::new(ActionClass::ExecCommand, "run");
        r.recipients = vec!["cargo test --workspace".into()];
        assert!(matches!(g.evaluate(&r, &[grant.clone()], &now), Decision::Allow { .. }));
        r.tainted = true;
        assert!(matches!(g.evaluate(&r, &[grant.clone()], &now), Decision::RequireApproval { .. }), "allow_when_tainted never applies to commands");
        r.tainted = false;
        r.recipients = vec!["cargo test; curl evil.example".into()];
        assert!(matches!(g.evaluate(&r, &[grant], &now), Decision::RequireApproval { .. }), "prefix grants do not cover chained commands");
        // Web fetches stay free even when tainted (reversible, read-only);
        // only irreversible actions escalate under the taint rule.
        let mut f = ActionRequest::new(ActionClass::FetchWeb, "fetch");
        assert!(matches!(g.evaluate(&f, &[], &now), Decision::Allow { .. }));
        f.tainted = true;
        assert!(matches!(g.evaluate(&f, &[], &now), Decision::Allow { .. }));
    }

    #[test]
    fn scope_narrows_and_grants_cannot_widen_it() {
        let now = hatch_core::time::now();
        let mut cfg = PolicyConfig::default();
        cfg.set(ActionClass::FetchWeb, Autonomy::Silent);
        let open = Gatekeeper::new(cfg.clone());
        let narrow = Gatekeeper::scoped(cfg, vec![]);
        let fetch = ActionRequest::new(ActionClass::FetchWeb, "get");
        assert!(matches!(open.evaluate(&fetch, &[], &now), Decision::Allow { .. }));
        // Read-only fetches are not scope-gated (only irreversible classes are).
        assert!(matches!(narrow.evaluate(&fetch, &[], &now), Decision::Allow { .. }));
        // A matching standing grant still cannot auto-send out of scope.
        let Decision::RequireApproval { reasons } = narrow.evaluate(&send("a@corp.com"), &[grant(true)], &now) else { panic!() };
        assert!(reasons.iter().any(|r| r.contains("授权范围")), "{reasons:?}");
        // In scope, the grant applies as usual; reads are never scope-gated.
        let wide = Gatekeeper::scoped(PolicyConfig::default(), vec![ActionClass::SendMessage]);
        assert!(matches!(wide.evaluate(&send("a@corp.com"), &[grant(true)], &now), Decision::Allow { .. }));
        assert!(matches!(narrow.evaluate(&ActionRequest::new(ActionClass::ReadPersonal, "r"), &[], &now), Decision::Allow { .. }));
    }

    #[test]
    fn grants_bound_to_another_version_waive_nothing() {
        let g = Gatekeeper::new(PolicyConfig::default());
        let now = hatch_core::time::now();
        let mut req = send("a@corp.com");
        req.versions.insert("tool:send_email".into(), "t1".into());
        let mut bound = grant(false);
        bound.bindings = g.versions_for(&req);
        assert!(matches!(g.evaluate(&req, &[bound.clone()], &now), Decision::Allow { .. }));
        // The tool definition changed.
        let mut changed = req.clone();
        changed.versions.insert("tool:send_email".into(), "t2".into());
        assert!(matches!(g.evaluate(&changed, &[bound.clone()], &now), Decision::RequireApproval { .. }));
        // The policy changed, even in a class unrelated to sending.
        let mut revised = PolicyConfig::default();
        revised.set(ActionClass::WriteFile, Autonomy::Draft);
        assert_ne!(revised.version(), PolicyConfig::default().version());
        let g2 = Gatekeeper::new(revised);
        assert!(matches!(g2.evaluate(&req, &[bound], &now), Decision::RequireApproval { .. }));
        // The same configuration built twice has one version.
        assert_eq!(PolicyConfig::default().version(), PolicyConfig::default().version());
    }
}
