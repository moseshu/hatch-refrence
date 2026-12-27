//! Offline connectors: a JSON mailbox and a file outbox.
//!
//! They power `--dry-run`, the evaluation sandbox and tests. The outbox writes
//! real `.eml` files so you can open exactly what *would* have been sent.

use super::mime::compose;
use super::{MailSender, MailSource, OutgoingMail, ParsedMail};
use hatch_core::time::parse_rfc3339;
use hatch_core::{Error, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// One mail in a fixture file.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FixtureMail {
    pub uid: u32,
    pub message_id: String,
    pub from: String,
    #[serde(default)]
    pub from_name: String,
    #[serde(default)]
    pub to: Vec<String>,
    pub subject: String,
    pub date: String,
    pub body: String,
}

impl FixtureMail {
    pub fn to_parsed(&self) -> Result<ParsedMail> {
        Ok(ParsedMail {
            uid: Some(self.uid),
            message_id: self.message_id.clone(),
            from_addr: self.from.to_ascii_lowercase(),
            from_name: self.from_name.clone(),
            to: self.to.clone(),
            subject: self.subject.clone(),
            sent_at: Some(parse_rfc3339(&self.date)?),
            body: self.body.clone(),
        })
    }
}

pub struct FixtureMailbox {
    account: String,
    mails: Vec<FixtureMail>,
}

impl FixtureMailbox {
    pub fn new(account: &str, mails: Vec<FixtureMail>) -> Self {
        let mut mails = mails;
        mails.sort_by_key(|m| m.uid);
        FixtureMailbox { account: account.to_string(), mails }
    }

    pub fn load(account: &str, path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Connector(format!("cannot read fixture {}: {e}", path.display())))?;
        Ok(Self::new(account, serde_json::from_str(&text)?))
    }
}

impl MailSource for FixtureMailbox {
    fn account(&self) -> String {
        self.account.clone()
    }

    fn fetch_new(&mut self, after_uid: Option<u32>, limit: usize) -> Result<Vec<ParsedMail>> {
        let mut out: Vec<ParsedMail> = self
            .mails
            .iter()
            .filter(|m| after_uid.map(|a| m.uid > a).unwrap_or(true))
            .map(FixtureMail::to_parsed)
            .collect::<Result<_>>()?;
        out.truncate(limit);
        Ok(out)
    }
}

/// Summary line of a mail written to the outbox.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OutboxEntry {
    pub message_id: String,
    pub to: Vec<String>,
    pub subject: String,
    pub file: String,
    /// Empty in an entry written before the sender was recorded.
    #[serde(default)]
    pub from: String,
}

/// Writes outgoing mail to a directory instead of sending it.
pub struct FileOutbox {
    dir: PathBuf,
    from: String,
    lock: Mutex<()>,
}

impl FileOutbox {
    pub fn new(dir: &Path, from: &str) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(FileOutbox { dir: dir.to_path_buf(), from: from.to_string(), lock: Mutex::new(()) })
    }

    pub fn entries(&self) -> Result<Vec<OutboxEntry>> {
        let index = self.dir.join("outbox.jsonl");
        if !index.exists() {
            return Ok(vec![]);
        }
        std::fs::read_to_string(index)?
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).map_err(Error::from))
            .collect()
    }
}

impl FileOutbox {
    /// The entries written for this outbox's own sender: the directory may
    /// hold mail of an account used before. An entry nobody can attribute is
    /// left out.
    pub fn own_entries(&self) -> Result<Vec<OutboxEntry>> {
        let own = |from: &str| from.eq_ignore_ascii_case(self.from.trim());
        Ok(self
            .entries()?
            .into_iter()
            .filter(|e| match e.from.trim() {
                "" => self.read_sent(&e.message_id).is_ok_and(|m| own(m.from_addr.trim())),
                from => own(from),
            })
            .collect())
    }
}

impl MailSender for FileOutbox {
    fn read_sent(&self, message_id: &str) -> Result<ParsedMail> {
        let entry = self.entries()?.into_iter().find(|e| e.message_id == message_id)
            .ok_or_else(|| Error::NotFound("发件箱中没有该 Message-ID".into()))?;
        let ws = self.dir.canonicalize()?;
        let path = self.dir.join(&entry.file).canonicalize()?;
        if !path.starts_with(&ws) { return Err(Error::Denied("发件箱路径越界".into())); }
        let parsed = super::parse::parse_rfc822(&std::fs::read(path)?, None)?;
        if parsed.message_id != message_id { return Err(Error::Connector("发件箱 Message-ID 与回执不一致".into())); }
        Ok(parsed)
    }

    fn send(&self, mail: &OutgoingMail) -> Result<String> {
        let _g = self.lock.lock().unwrap();
        hatch_core::audit::json("outbox.mail", mail);
        let mut m = mail.clone();
        m.from = self.from.clone();
        let (id, wire) = compose(&m, &hatch_core::time::now());
        let n = self.entries()?.len() + 1;
        let file = format!("{n:04}-{}.eml", id.trim_matches(|c| c == '<' || c == '>').replace(['@', '/'], "_"));
        std::fs::write(self.dir.join(&file), wire)?;
        let entry = OutboxEntry { message_id: id.clone(), to: m.to.clone(), subject: m.subject.clone(), file, from: m.from.clone() };
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("outbox.jsonl"))?;
        writeln!(f, "{}", serde_json::to_string(&entry)?)?;
        Ok(id)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/mail/fixture.rs"]
mod tests;
