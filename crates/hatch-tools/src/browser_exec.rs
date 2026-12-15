//! Executors for approved browser actions: open a page, click (navigate or
//! submit). They run wherever the approval is executed — in the chat process
//! or in `hatch approvals approve` — and reach the live tab through the
//! broker. A submission is re-verified against the approved page, element and
//! form right before the click.

use crate::builtin::browser::{check_owner, check_session_mutable};
use crate::executors::{ActionExecutor, ExecContext};
use hatch_browser::{Broker, ClickExpect, ClickKind};
use hatch_core::{Error, Result};
use hatch_policy::ApprovalQueue;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OpenPayload {
    pub url: String,
    #[serde(default)]
    pub session: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ClickPayload {
    pub session: String,
    #[serde(rename = "ref")]
    pub reference: u32,
    pub kind: ClickKind,
    pub expect: ClickExpect,
    #[serde(default)]
    pub screenshot: Option<String>,
}

pub struct BrowserOpenExecutor {
    pub broker: Arc<Broker>,
}

impl ActionExecutor for BrowserOpenExecutor {
    fn verify(&self, _payload: &Value, _receipt: &str, _ctx: &ExecContext) -> Result<crate::verification::EvidenceCheck> {
        Ok(crate::verification::EvidenceCheck::not_applicable(
            "browser-open-v1",
            "页面导航（fetch_web），无持久效果可独立回读；加载后的页面即回执",
        ))
    }

    fn kind(&self) -> &'static str {
        "browser_open"
    }

    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
        let p: OpenPayload = serde_json::from_value(payload.clone())?;
        let view = match &p.session {
            Some(s) => {
                check_owner(s, ctx.db, ctx.origin)?;
                check_session_mutable(s, ctx.db, &ctx.now)?;
                self.broker.navigate(ctx.db, s, &p.url, ctx.cancel)
            }
            None => self.broker.open(ctx.db, ctx.origin, &p.url, ctx.cancel),
        }
        .map_err(Error::from)?;
        let mut rendered = view.render();
        if let Some(s) = &p.session {
            if let Ok(Some(prev)) =
                ApprovalQueue::new(ctx.db).latest_executed_browser_submit_for_session(ctx.origin, s)
            {
                rendered.push_str(&format!(
                    "\n（提示：会话 {s} 此前已执行浏览器提交审批 {}；如需查看提交后的结果页及其中链接，可调用 approval_status(id=\"{}\") 或 browser_back。）",
                    prev.id, prev.id
                ));
            }
        }
        Ok(rendered)
    }
}

pub struct BrowserClickExecutor {
    pub broker: Arc<Broker>,
}

impl ActionExecutor for BrowserClickExecutor {
    fn verify(&self, _payload: &Value, _receipt: &str, _ctx: &ExecContext) -> Result<crate::verification::EvidenceCheck> {
        // Navigate/Local clicks are read-only. A Submit click is
        // re-verified against the approved page, element and form
        // immediately before it fires (see execute), and its effect
        // is the resulting page — there is no generic independent
        // read-back of a form submission's server-side effect.
        Ok(crate::verification::EvidenceCheck::not_applicable(
            "browser-click-v1",
            "导航/页面点击为只读；提交点击在执行前已按批准的页面/元素/表单复核，效果由提交后页面呈现，无通用独立回读",
        ))
    }

    fn kind(&self) -> &'static str {
        "browser_click"
    }

    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
        let p: ClickPayload = serde_json::from_value(payload.clone())?;
        if p.kind == ClickKind::Payment {
            return Err(Error::Denied("支付只能由你本人完成，hatch 不会点击支付".into()));
        }
        check_owner(&p.session, ctx.db, ctx.origin)?;
        if p.kind != ClickKind::Submit {
            check_session_mutable(&p.session, ctx.db, &ctx.now)?;
        }
        // Submissions are checked against exactly what was approved; links only against the page and element.
        let expect = if p.kind == ClickKind::Submit { p.expect.clone() } else { ClickExpect { form: vec![], ..p.expect.clone() } };
        let view = self.broker.click(ctx.db, &p.session, p.reference, Some(&expect), ctx.cancel).map_err(Error::from)?;
        let head = if p.kind == ClickKind::Submit { "已提交。提交后的页面：\n" } else { "" };
        Ok(format!("{head}{}", view.render()))
    }
}
