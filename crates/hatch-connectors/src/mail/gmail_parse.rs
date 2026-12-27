//! Parsing the Gmail helper's JSON output (`+triage` / `+read` /
//! `+send`). Shapes are parsed tolerantly (several key spellings
//! accepted) because the helper's JSON is only documented by example
//! (`jq '.[].subject'`, `jq '.body_text'`).

use super::ParsedMail;
use chrono::{DateTime, Utc};
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_core::{Error, Result};
use serde_json::Value;

pub(crate) fn get_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            return Some(s);
        }
    }
    None
}

pub(crate) fn get_string(v: &Value, keys: &[&str]) -> Option<String> {
    get_str(v, keys).map(str::to_string)
}

/// Split `Name <addr>`, a bare address, or a bare name.
pub(crate) fn parse_sender(raw: &str) -> (String, String) {
    let raw = raw.trim();
    if let Some((name, rest)) = raw.split_once('<') {
        let addr = rest.trim_end_matches('>').trim().to_string();
        (name.trim().to_string(), addr)
    } else if raw.contains('@') {
        (String::new(), raw.to_string())
    } else {
        (raw.to_string(), String::new())
    }
}

pub(crate) fn parse_sent_at(v: &Value) -> Option<Timestamp> {
    let s = match v {
        Value::String(s) => Some(s.as_str()),
        Value::Object(_) => get_str(v, &["user_local", "rfc3339", "value"]),
        _ => None,
    }?;
    parse_rfc3339(s).ok().or_else(|| {
        DateTime::parse_from_rfc2822(s)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    })
}

pub(crate) struct TriageItem {
    pub(crate) id: String,
}

pub(crate) fn parse_triage_list(text: &str) -> Result<Vec<TriageItem>> {
    let v: Value = serde_json::from_str(text)
        .map_err(|e| Error::Connector(format!("解析 +triage 输出失败：{e}")))?;
    // The helper's real output wraps the list in a `messages` object
    // (`{"messages": [...]}`); a bare array is accepted too.
    let arr = v
        .as_array()
        .or_else(|| v.get("messages").and_then(Value::as_array))
        .ok_or_else(|| Error::Connector("+triage 输出不是 JSON 数组".into()))?;
    let mut items = Vec::new();
    for it in arr {
        let id = get_string(it, &["id", "message_id", "messageId"])
            .ok_or_else(|| Error::Connector("+triage 输出缺少消息 id".into()))?;
        items.push(TriageItem { id });
    }
    Ok(items)
}

/// One address value: a string (`"Name <addr>"` / bare address) or an
/// object (`{"email": ..., "name": ...}`) — the helper returns the
/// object form for `from` / `to` entries.
fn address_value(v: &Value) -> Option<(String, String)> {
    match v {
        Value::String(s) => Some(parse_sender(s)),
        Value::Object(_) => {
            let addr = get_string(v, &["email", "address"]).unwrap_or_default();
            let name = get_string(v, &["name", "display_name"]).unwrap_or_default();
            if addr.is_empty() && name.is_empty() {
                None
            } else {
                Some((name, addr))
            }
        }
        _ => None,
    }
}

pub(crate) fn parse_read_message(text: &str, fallback_id: &str) -> Result<ParsedMail> {
    let v: Value = serde_json::from_str(text)
        .map_err(|e| Error::Connector(format!("解析 +read 输出失败：{e}")))?;
    // `--headers` may nest the headers under a `headers` object.
    let headers = v.get("headers").cloned().unwrap_or(Value::Null);
    // The helper returns `from` as an object (`{"email", "name"}`);
    // a plain string is accepted too.
    let (from_name, from_addr) = v
        .get("from")
        .or_else(|| v.get("sender"))
        .and_then(address_value)
        .or_else(|| get_string(&headers, &["From", "from"]).map(|raw| parse_sender(&raw)))
        .unwrap_or_default();
    let to = match v.get("to").or_else(|| headers.get("To")) {
        Some(Value::String(s)) => s.split(',').map(|a| a.trim().to_string()).collect(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|e| match e {
                Value::String(s) => Some(s.clone()),
                Value::Object(_) => address_value(e).map(|(_, addr)| addr),
                _ => None,
            })
            .filter(|a| !a.is_empty())
            .collect(),
        _ => vec![],
    };
    let subject = get_string(&v, &["subject"])
        .or_else(|| get_string(&headers, &["Subject", "subject"]))
        .unwrap_or_default();
    let sent_at = v
        .get("date")
        .or_else(|| v.get("message_sent_at"))
        .or_else(|| headers.get("Date"))
        .and_then(parse_sent_at);
    let body = get_string(&v, &["body_text", "body"]).unwrap_or_default();
    let message_id = get_string(&v, &["id", "message_id", "messageId"])
        .unwrap_or_else(|| fallback_id.to_string());
    Ok(ParsedMail {
        uid: None,
        message_id,
        from_addr,
        from_name,
        to,
        subject,
        sent_at,
        body,
    })
}

/// Ids from a `users messages list` response
/// (`{"messages": [{"id": ...}, ...]}`). An empty result has no `messages`;
/// anything else that cannot be read is an error, not "no mail".
pub(crate) fn parse_message_list_ids(text: &str) -> Result<Vec<String>> {
    let unreadable = || Error::Connector("无法读懂邮件列表".into());
    let reply: Value = serde_json::from_str(text).map_err(|_| unreadable())?;
    let items = match reply.as_object().ok_or_else(unreadable)?.get("messages") {
        None => return Ok(Vec::new()),
        Some(items) => items.as_array().ok_or_else(unreadable)?,
    };
    items
        .iter()
        .map(|item| get_string(item, &["id"]).filter(|id| !id.is_empty()).ok_or_else(unreadable))
        .collect()
}

/// The id Gmail gave the sent mail. Only an id is a receipt: any other output
/// says nothing about whether the mail went out.
pub(crate) fn parse_send_id(text: &str) -> Option<String> {
    let reply = serde_json::from_str::<Value>(text).ok()?;
    get_string(&reply, &["id", "message_id", "messageId"])
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

#[cfg(test)]
#[path = "../../tests/unit/mail/gmail_parse.rs"]
mod tests;
