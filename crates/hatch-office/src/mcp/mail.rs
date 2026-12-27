//! `hatch-mail-mcp`: one mailbox as MCP tools.
//!
//! Mail is kept in a database of this server's own, never in the assistant's.
//! Addresses are shown as they are: the user approves a call by its real
//! recipients, so the server cannot hide them behind codes.

use super::{plain_address, Attempts, Service, ToolDef, SEND_AGAIN_ARG};
use hatch_connectors::{MailRepo, MailSender, MailSource, OutgoingMail, ParsedMail};
use hatch_core::secrets::{contains_secret, redact};
use hatch_core::time::{fmt_local, now};
use hatch_core::{Error, Result};
use hatch_store::Db;
use hatch_tools::tool::{arg_opt_str, arg_str, arg_str_list, arg_u64};
use hatch_tools::ws_exec::cap_head_tail;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;

/// Most mails one sync brings in.
const SYNC_LIMIT: usize = 200;
const BODY_CHARS: usize = 20_000;
const SNIPPET_CHARS: usize = 160;

/// How mail leaves the mailbox.
pub struct Outgoing {
    pub sender: Box<dyn MailSender>,
    /// Whether the provider can show a sent mail again.
    pub readable: bool,
    /// Whether the provider can be told which mail this one answers.
    pub replies: bool,
    /// Whether a plain error means that nothing was sent. An SMTP submission
    /// reports its uncertain part itself; a helper process that failed says
    /// nothing about what it did before.
    pub errors_are_final: bool,
    /// The helper program sending depends on, if any.
    pub helper: Option<PathBuf>,
}

pub struct MailService {
    pub db: Db,
    /// The address mail is read for and sent from.
    pub account: String,
    pub tz: chrono_tz::Tz,
    pub source: Mutex<Box<dyn MailSource + Send>>,
    /// `None` unless sending was switched on.
    pub outgoing: Option<Outgoing>,
}

impl MailService {
    /// Bring in new mail. True when the mailbox may hold more of it.
    fn sync(&self) -> Result<bool> {
        let mut source = self.source.lock().map_err(|_| Error::Connector("邮箱连接不可用".into()))?;
        let repo = MailRepo::new(&self.db);
        let mailbox = source.cursor_key();
        let mails = source.fetch_new(repo.cursor(&mailbox)?, SYNC_LIMIT)?;
        let more = mails.len() >= SYNC_LIMIT;
        for mail in mails {
            repo.store(&self.account, &mail, &now())?;
            if let Some(uid) = mail.uid {
                repo.set_cursor(&mailbox, uid)?;
            }
        }
        Ok(more)
    }

    fn search(&self, args: &Value) -> Result<String> {
        let mut out = String::new();
        // What is stored is still worth showing, but never as if it were
        // up to date.
        match self.sync() {
            Ok(false) => {}
            Ok(true) => out.push_str("注意：邮箱里可能还有较新的邮件没有同步，再搜索一次会继续同步。\n"),
            Err(e) => {
                out.push_str(&format!("注意：未能从邮箱同步新邮件（{e}），以下只是之前已同步的邮件。\n"));
            }
        }
        let limit = arg_u64(args, "limit", 10).clamp(1, 50) as usize;
        let query = arg_opt_str(args, "query").unwrap_or_default();
        let found = MailRepo::new(&self.db).search_keywords(&self.account, query, arg_opt_str(args, "from"), limit)?;
        if found.mails.is_empty() {
            out.push_str("已同步的邮件里没有符合条件的。更早的邮件可能没有同步，这不能说明邮箱里没有。");
            return Ok(out);
        }
        if found.partial {
            out.push_str("没有邮件包含全部关键词，以下只匹配了其中一部分。\n");
        }
        for m in found.mails {
            let flat = m.body.split_whitespace().collect::<Vec<_>>().join(" ");
            let snippet: String = flat.chars().take(SNIPPET_CHARS).collect();
            out.push_str(&redact(&format!(
                "- id: {}\n  时间: {}\n  发件人: {} <{}>\n  主题: {}\n  摘要: {snippet}\n",
                m.id,
                self.when(m.sent_at.as_ref()),
                m.from_name,
                m.from_addr,
                m.subject
            )));
        }
        Ok(out)
    }

    fn when(&self, at: Option<&hatch_core::time::Timestamp>) -> String {
        at.map_or_else(|| "不明".into(), |t| fmt_local(t, &self.tz))
    }

    fn read(&self, args: &Value) -> Result<String> {
        let m = MailRepo::new(&self.db).get(arg_str(args, "id")?)?;
        if !m.account.eq_ignore_ascii_case(&self.account) {
            return Err(Error::NotFound(format!("mail {}", m.id)));
        }
        Ok(redact(&format!(
            "Message-ID: {}\n时间: {}\n发件人: {} <{}>\n收件人: {}\n主题: {}\n\n{}",
            m.message_id,
            self.when(m.sent_at.as_ref()),
            m.from_name,
            m.from_addr,
            m.to.join(", "),
            m.subject,
            cap_head_tail(&m.body, BODY_CHARS)
        )))
    }

    fn outgoing(&self) -> Result<&Outgoing> {
        self.outgoing.as_ref().ok_or_else(|| Error::Denied("本服务没有开启发信（--allow-send）".into()))
    }

    fn send(&self, args: &Value) -> Result<String> {
        let outgoing = self.outgoing()?;
        let mut to: Vec<String> = arg_str_list(args, "to").iter().map(|a| a.trim().to_ascii_lowercase()).collect();
        to.sort();
        to.dedup();
        if to.is_empty() || !to.iter().all(|a| plain_address(a)) {
            return Err(Error::Invalid("`to` 需要一个或多个完整的邮箱地址".into()));
        }
        let (subject, body) = (arg_str(args, "subject")?, arg_str(args, "body")?);
        let reply_to = arg_opt_str(args, "in_reply_to");
        if [Some(subject), reply_to].into_iter().flatten().any(|h| h.contains(['\r', '\n'])) {
            return Err(Error::Invalid("主题和 Message-ID 不能换行".into()));
        }
        if reply_to.is_some() && !outgoing.replies {
            return Err(Error::Invalid("这个邮箱不支持 in_reply_to：请去掉它，作为新邮件发送".into()));
        }
        if contains_secret(&format!("{subject} {body}")) {
            return Err(Error::SecretRejected("邮件里含有密码或密钥一类内容".into()));
        }
        if let Some(helper) = outgoing.helper.as_ref().filter(|h| !h.is_file()) {
            return Err(Error::not_attempted(format!("找不到发信程序 {}", helper.display())));
        }
        outgoing.sender.ready()?;
        let recipients = to.join(",");
        let mail = OutgoingMail {
            from: self.account.clone(),
            to,
            subject: subject.into(),
            body: body.into(),
            in_reply_to: reply_to.map(str::to_string),
            references: reply_to.map(str::to_string).into_iter().collect(),
        };
        let again = args.get(SEND_AGAIN_ARG).and_then(Value::as_bool).unwrap_or(false);
        let unsent = |e: &Error| match e {
            Error::NotAttempted { .. } | Error::Invalid(_) => true,
            Error::UnknownOutcome(_) | Error::PartiallyApplied(_) => false,
            _ => outgoing.errors_are_final,
        };
        Attempts::new(&self.db).run(
            &["mail", &self.account, &recipients, subject, body, reply_to.unwrap_or_default()],
            again,
            &now(),
            unsent,
            || {
                let id = outgoing.sender.send(&mail)?;
                Ok(format!("已从 {} 发送给 {recipients}，邮件 ID：{id}", self.account))
            },
        )
    }

    fn read_sent(&self, args: &Value) -> Result<String> {
        let ParsedMail { to, subject, body, .. } = self.outgoing()?.sender.read_sent(arg_str(args, "id")?)?;
        Ok(redact(&format!(
            "收件人: {}\n主题: {subject}\n\n{}",
            to.join(", "),
            cap_head_tail(&body, BODY_CHARS)
        )))
    }
}

impl Service for MailService {
    fn name(&self) -> &'static str {
        "hatch-mail-mcp"
    }

    fn tools(&self) -> Vec<ToolDef> {
        let account = &self.account;
        let mut tools = vec![
            ToolDef {
                name: "search_mail",
                description: format!(
                    "Search the mail of {account} fetched so far, by keywords over sender, subject and body. Fetches new mail first, up to {SYNC_LIMIT} at a time and oldest first; older mail may never have been fetched: finding nothing does not mean the mailbox has none. An empty query lists recent mail."
                ),
                input_schema: json!({"type": "object", "additionalProperties": false, "properties": {
                    "query": {"type": "string", "description": "Keywords separated by spaces"},
                    "from": {"type": "string", "description": "Only mail from exactly this address"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Default 10"}
                }}),
            },
            ToolDef {
                name: "read_mail",
                description: format!("Read one mail of {account} in full, by the id search_mail returned."),
                input_schema: json!({"type": "object", "additionalProperties": false, "required": ["id"], "properties": {
                    "id": {"type": "string"}
                }}),
            },
        ];
        if let Some(outgoing) = &self.outgoing {
            let mut properties = json!({
                "to": {"type": "array", "minItems": 1, "items": {"type": "string"}},
                "subject": {"type": "string"},
                "body": {"type": "string"},
                SEND_AGAIN_ARG: {"type": "boolean", "description": "Only after an identical mail was refused as already sent or uncertain, and the user wants it sent again"}
            });
            if outgoing.replies {
                properties["in_reply_to"] = json!({"type": "string", "description": "Message-ID of the mail being replied to"});
            }
            tools.push(ToolDef {
                name: "send_mail",
                description: format!(
                    "Send a mail from {account}. It leaves at once when the call runs. Recipients must be full addresses."
                ),
                input_schema: json!({"type": "object", "additionalProperties": false, "required": ["to", "subject", "body"], "properties": properties}),
            });
            if outgoing.readable {
                tools.push(ToolDef {
                    name: "read_sent",
                    description: "Read a sent mail back by the id send_mail returned.".into(),
                    input_schema: json!({"type": "object", "additionalProperties": false, "required": ["id"], "properties": {
                        "id": {"type": "string"}
                    }}),
                });
            }
        }
        tools
    }

    fn call(&self, tool: &str, args: &Value) -> Result<String> {
        match tool {
            "search_mail" => self.search(args),
            "read_mail" => self.read(args),
            "send_mail" => self.send(args),
            "read_sent" => self.read_sent(args),
            other => Err(Error::Invalid(format!("unknown tool `{other}`"))),
        }
    }
}
