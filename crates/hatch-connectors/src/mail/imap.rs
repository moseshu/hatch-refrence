//! A deliberately small IMAP4rev1 client: LOGIN, ID, SELECT, UID SEARCH,
//! UID FETCH BODY.PEEK[], LOGOUT. `BODY.PEEK` never sets the \Seen flag, so
//! triage does not mark the user's mail as read.
//!
//! NetEase mailboxes (126 / 163 / yeah.net) reject SELECT with "Unsafe Login"
//! unless the client first identifies itself with the RFC 2971 `ID` command,
//! which is why `send_id` exists.

use super::parse::parse_rfc822;
use super::{MailSource, ParsedMail};
use chrono::Duration;
use hatch_core::{Error, Result};
use std::io::{BufRead, BufReader, Read, Write};

/// One tagged command's untagged lines and literals.
#[derive(Debug, Default)]
pub struct Response {
    pub lines: Vec<String>,
    pub literals: Vec<Vec<u8>>,
}

pub struct ImapSession<S: Read + Write> {
    stream: BufReader<S>,
    tag: u32,
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn literal_len(line: &str) -> Option<usize> {
    let t = line.trim_end();
    if !t.ends_with('}') {
        return None;
    }
    let open = t.rfind('{')?;
    t[open + 1..t.len() - 1].trim_end_matches('+').parse().ok()
}

impl<S: Read + Write> ImapSession<S> {
    /// Wrap a connected stream and consume the server greeting.
    pub fn new(stream: S) -> Result<Self> {
        let mut s = ImapSession { stream: BufReader::new(stream), tag: 0 };
        let greeting = s.read_line()?;
        if !greeting.starts_with("* OK") && !greeting.starts_with("* PREAUTH") {
            return Err(Error::Connector(format!("unexpected IMAP greeting: {}", greeting.trim())));
        }
        Ok(s)
    }

    fn read_line(&mut self) -> Result<String> {
        let mut buf = Vec::new();
        let n = self.stream.read_until(b'\n', &mut buf)?;
        if n == 0 {
            return Err(Error::Connector("IMAP connection closed".into()));
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    /// Send a command and collect the response up to its tagged completion.
    pub fn command(&mut self, cmd: &str) -> Result<Response> {
        self.tag += 1;
        let tag = format!("h{}", self.tag);
        self.stream.get_mut().write_all(format!("{tag} {cmd}\r\n").as_bytes())?;
        self.stream.get_mut().flush()?;
        let mut resp = Response::default();
        loop {
            let line = self.read_line()?;
            if let Some(rest) = line.strip_prefix(&format!("{tag} ")) {
                let rest = rest.trim();
                if rest.starts_with("OK") {
                    return Ok(resp);
                }
                let verb = cmd.split_whitespace().next().unwrap_or("");
                return Err(Error::Connector(format!("IMAP {verb} failed: {rest}")));
            }
            if let Some(n) = literal_len(&line) {
                let mut lit = vec![0u8; n];
                self.stream.read_exact(&mut lit)?;
                resp.literals.push(lit);
            }
            resp.lines.push(line);
        }
    }

    pub fn login(&mut self, user: &str, pass: &str) -> Result<()> {
        self.command(&format!("LOGIN {} {}", quote(user), quote(pass))).map(|_| ())
    }

    pub fn id(&mut self) -> Result<()> {
        self.command(&format!(
            "ID (\"name\" \"hatch-refrence\" \"version\" \"{}\" \"vendor\" \"Moses\")",
            env!("CARGO_PKG_VERSION")
        ))
        .map(|_| ())
    }

    pub fn select(&mut self, mailbox: &str) -> Result<()> {
        self.command(&format!("SELECT {}", quote(mailbox))).map(|_| ())
    }

    /// `UID SEARCH <criteria>` → UIDs.
    pub fn uid_search(&mut self, criteria: &str) -> Result<Vec<u32>> {
        let r = self.command(&format!("UID SEARCH {criteria}"))?;
        let mut out = Vec::new();
        for l in r.lines {
            if let Some(rest) = l.strip_prefix("* SEARCH") {
                out.extend(rest.split_whitespace().filter_map(|x| x.parse::<u32>().ok()));
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// Raw RFC 822 bytes of one message, without setting \Seen.
    pub fn uid_fetch(&mut self, uid: u32) -> Result<Vec<u8>> {
        let mut r = self.command(&format!("UID FETCH {uid} BODY.PEEK[]"))?;
        if r.literals.is_empty() {
            return Err(Error::Connector(format!("no body returned for UID {uid}")));
        }
        Ok(r.literals.swap_remove(0))
    }

    pub fn logout(&mut self) -> Result<()> {
        // Servers may close the socket right after BYE; ignore that.
        let _ = self.command("LOGOUT");
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct ImapConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub mailbox: String,
    /// Send RFC 2971 ID before SELECT (required by NetEase mailboxes).
    pub send_id: bool,
}

impl ImapConfig {
    pub fn needs_id(host: &str) -> bool {
        ["126.com", "163.com", "yeah.net", "188.com"].iter().any(|d| host.ends_with(d))
    }
}

/// IMAP-backed [`MailSource`]. The password lives only in memory.
pub struct ImapSource {
    cfg: ImapConfig,
    password: String,
}

impl ImapSource {
    pub fn new(cfg: ImapConfig, password: String) -> Self {
        ImapSource { cfg, password }
    }

    /// Run the fetch protocol over any stream (TLS in production, scripted in tests).
    pub fn fetch_over<S: Read + Write>(
        &self,
        stream: S,
        after_uid: Option<u32>,
        limit: usize,
        now: &hatch_core::time::Timestamp,
    ) -> Result<Vec<ParsedMail>> {
        let mut s = ImapSession::new(stream)?;
        s.login(&self.cfg.username, &self.password)?;
        if self.cfg.send_id {
            s.id()?;
        }
        s.select(&self.cfg.mailbox)?;
        let criteria = match after_uid {
            Some(u) => format!("UID {}:*", u + 1),
            None => format!("SINCE {}", (*now - Duration::days(7)).format("%d-%b-%Y")),
        };
        let mut uids: Vec<u32> = s.uid_search(&criteria)?.into_iter().filter(|u| after_uid.map(|a| *u > a).unwrap_or(true)).collect();
        // The caller moves its cursor to the last mail it gets, so whatever
        // does not fit has to come after that one.
        uids.truncate(limit);
        let mut out = Vec::new();
        for uid in uids {
            let raw = s.uid_fetch(uid)?;
            // One broken mail must not keep back every later one, nor
            // disappear without a word.
            out.push(parse_rfc822(&raw, Some(uid)).unwrap_or_else(|_| unreadable(uid, &raw)));
        }
        s.logout()?;
        Ok(out)
    }
}

/// What stands in for a mail that cannot be parsed.
fn unreadable(uid: u32, raw: &[u8]) -> ParsedMail {
    let digest = hatch_core::ids::digest(&[&uid.to_string(), &String::from_utf8_lossy(raw)]);
    ParsedMail {
        uid: Some(uid),
        message_id: format!("<{}@unreadable.hatch.generated>", &digest[..24]),
        from_addr: String::new(),
        from_name: String::new(),
        to: vec![],
        subject: "（无法解析的邮件）".into(),
        sent_at: None,
        body: format!("邮箱里 UID 为 {uid} 的邮件无法解析，请直接在邮箱中查看。"),
    }
}

impl MailSource for ImapSource {
    fn account(&self) -> String {
        self.cfg.username.to_ascii_lowercase()
    }

    fn fetch_new(&mut self, after_uid: Option<u32>, limit: usize) -> Result<Vec<ParsedMail>> {
        let stream = crate::tls::connect(&self.cfg.host, self.cfg.port, std::time::Duration::from_secs(30))?;
        self.fetch_over(stream, after_uid, limit, &hatch_core::time::now())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/mail/imap.rs"]
mod tests;
