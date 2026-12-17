//! RFC 822 parsing (charset-aware, including GBK/GB18030 used by Chinese mail).

use super::ParsedMail;
use chrono::{TimeZone, Utc};
use hatch_core::{ids, Error, Result};
use mail_parser::MessageParser;

const MAX_BODY_CHARS: usize = 20_000;

pub fn parse_rfc822(raw: &[u8], uid: Option<u32>) -> Result<ParsedMail> {
    let msg = MessageParser::default()
        .parse(raw)
        .ok_or_else(|| Error::Connector("unparsable message".into()))?;
    let (from_addr, from_name) = msg
        .from()
        .and_then(|a| a.first())
        .map(|a| {
            (
                a.address().unwrap_or_default().to_ascii_lowercase(),
                a.name().unwrap_or_default().to_string(),
            )
        })
        .unwrap_or_default();
    let to = msg
        .to()
        .map(|a| a.iter().filter_map(|x| x.address().map(|s| s.to_ascii_lowercase())).collect())
        .unwrap_or_default();
    let message_id = match msg.message_id() {
        Some(id) if !id.is_empty() => format!("<{}>", id.trim_matches(|c| c == '<' || c == '>')),
        _ => format!("<{}@hatch.generated>", &ids::digest(&[&String::from_utf8_lossy(raw)])[..24]),
    };
    let sent_at = msg.date().and_then(|d| Utc.timestamp_opt(d.to_timestamp(), 0).single());
    let mut body: String = msg.body_text(0).map(|b| b.into_owned()).unwrap_or_default();
    if body.chars().count() > MAX_BODY_CHARS {
        body = body.chars().take(MAX_BODY_CHARS).collect::<String>() + "\n[……正文过长已截断]";
    }
    Ok(ParsedMail {
        uid,
        message_id,
        from_addr,
        from_name,
        to,
        subject: msg.subject().unwrap_or_default().to_string(),
        sent_at,
        body,
    })
}

#[cfg(test)]
#[path = "../../tests/unit/mail/parse.rs"]
mod tests;
