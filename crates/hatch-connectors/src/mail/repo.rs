//! Local mail store and per-account UID cursor.
//!
//! Every query names the account it reads for (case ignored): the store may
//! hold mail of an account used before, which is not the current one's to see.

use super::ParsedMail;
use hatch_core::time::{parse_rfc3339, to_rfc3339, Timestamp};
use hatch_core::{ids, Error, Result};
use hatch_store::{params, rusqlite, Db, DbResultExt, OptionalExtension};
use serde::Serialize;

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct StoredMail {
    pub id: String,
    pub account: String,
    pub message_id: String,
    pub uid: Option<u32>,
    pub from_addr: String,
    pub from_name: String,
    pub to: Vec<String>,
    pub subject: String,
    pub sent_at: Option<Timestamp>,
    pub body: String,
}

pub struct MailSearchResults {
    pub mails: Vec<StoredMail>,
    /// Only some of the search terms matched. The caller should expose
    /// that distinction before treating these as responsive evidence.
    pub partial: bool,
}

pub fn mail_id(account: &str, message_id: &str) -> String {
    ids::stable_id("mail", &[account, message_id])
}

const COLS: &str = "id, account, message_id, uid, from_addr, from_name, to_addrs, subject, sent_at, body";

fn row_to_mail(r: &rusqlite::Row) -> rusqlite::Result<StoredMail> {
    let to: String = r.get(6)?;
    let sent: Option<String> = r.get(8)?;
    Ok(StoredMail {
        id: r.get(0)?,
        account: r.get(1)?,
        message_id: r.get(2)?,
        uid: r.get::<_, Option<i64>>(3)?.map(|u| u as u32),
        from_addr: r.get(4)?,
        from_name: r.get(5)?,
        to: serde_json::from_str(&to).unwrap_or_default(),
        subject: r.get(7)?,
        sent_at: sent.and_then(|s| parse_rfc3339(&s).ok()),
        body: r.get(9)?,
    })
}

pub struct MailRepo<'a> {
    db: &'a Db,
}

impl<'a> MailRepo<'a> {
    pub fn new(db: &'a Db) -> Self {
        MailRepo { db }
    }

    /// Store a mail; returns `(id, newly_inserted)`. Re-fetching is harmless,
    /// also of a mail stored under an id made another way.
    pub fn store(&self, account: &str, m: &ParsedMail, now: &Timestamp) -> Result<(String, bool)> {
        let known = self
            .db
            .conn()
            .query_row(
                "SELECT id FROM mail_messages WHERE message_id = ?2 AND lower(account) = lower(?1)",
                params![account, m.message_id],
                |r| r.get(0),
            )
            .optional()
            .db()?;
        if let Some(id) = known {
            return Ok((id, false));
        }
        let id = mail_id(account, &m.message_id);
        let n = self
            .db
            .conn()
            .execute(
                &format!("INSERT OR IGNORE INTO mail_messages({COLS}, fetched_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)"),
                params![
                    id,
                    account,
                    m.message_id,
                    m.uid.map(|u| u as i64),
                    m.from_addr,
                    m.from_name,
                    serde_json::to_string(&m.to)?,
                    m.subject,
                    m.sent_at.map(|t| to_rfc3339(&t)),
                    m.body,
                    to_rfc3339(now)
                ],
            )
            .db()?;
        Ok((id, n > 0))
    }

    pub fn get(&self, id: &str) -> Result<StoredMail> {
        self.db
            .conn()
            .query_row(&format!("SELECT {COLS} FROM mail_messages WHERE id = ?1"), params![id], row_to_mail)
            .optional()
            .db()?
            .ok_or_else(|| Error::NotFound(format!("mail {id}")))
    }

    pub fn recent(&self, account: &str, limit: usize) -> Result<Vec<StoredMail>> {
        let conn = self.db.conn();
        let mut st = conn.prepare(&format!(
                "SELECT {COLS} FROM mail_messages WHERE lower(account) = lower(?1) ORDER BY sent_at DESC LIMIT ?2"
            ))
            .db()?;
        let rows = st.query_map(params![account, limit as i64], row_to_mail).db()?;
        rows.collect::<rusqlite::Result<Vec<_>>>().db()
    }

    /// Substring search over sender, subject and body.
    pub fn search(&self, account: &str, query: &str, limit: usize) -> Result<Vec<StoredMail>> {
        let like = format!("%{}%", query.replace(['%', '_'], ""));
        let conn = self.db.conn();
        let mut st = conn.prepare(&format!(
                "SELECT {COLS} FROM mail_messages
                 WHERE lower(account) = lower(?3)
                   AND (subject LIKE ?1 OR body LIKE ?1 OR from_addr LIKE ?1 OR from_name LIKE ?1)
                 ORDER BY sent_at DESC LIMIT ?2"
            ))
            .db()?;
        let rows = st.query_map(params![like, limit as i64, account], row_to_mail).db()?;
        rows.collect::<rusqlite::Result<Vec<_>>>().db()
    }

    /// Match keywords across sender, subject and body. Prefer the whole
    /// phrase, then all keywords. Return partial matches only if there is
    /// no full match. A sender filter applies to every match.
    pub fn search_keywords(
        &self,
        account: &str,
        query: &str,
        from: Option<&str>,
        limit: usize,
    ) -> Result<MailSearchResults> {
        const MAX_TERMS: usize = 12;
        let query = query.trim();
        let mut terms = Vec::new();
        for term in query
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | '、' | ';' | '；'))
            .filter(|term| !term.is_empty())
        {
            let term = term.to_ascii_lowercase();
            if !terms.contains(&term) {
                terms.push(term);
            }
            if terms.len() > MAX_TERMS {
                return Err(Error::Invalid(format!(
                    "mail search accepts up to {MAX_TERMS} distinct keywords"
                )));
            }
        }
        let from = from.map(str::trim).filter(|s| !s.is_empty());
        let contains = "(instr(lower(subject), VALUE) > 0 OR instr(lower(body), VALUE) > 0
            OR instr(lower(from_addr), VALUE) > 0 OR instr(lower(from_name), VALUE) > 0)";
        let scores = (0..terms.len())
            .map(|i| contains.replace("VALUE", &format!("?{}", i + 5)))
            .collect::<Vec<_>>();
        let score = if scores.is_empty() {
            "0".into()
        } else {
            scores.join(" + ")
        };
        let phrase = contains.replace("VALUE", "?3");
        let conn = self.db.conn();
        let mut stmt = conn
            .prepare(&format!(
                "WITH ranked AS (
                SELECT {COLS}, {phrase} AS phrase, {score} AS hits
                FROM mail_messages
                WHERE lower(account) = lower(?4) AND (?1 IS NULL OR lower(from_addr) = lower(?1))
            )
            SELECT {COLS}, phrase, hits FROM ranked WHERE ?3 = '' OR phrase OR hits > 0
            ORDER BY phrase DESC, hits DESC, sent_at DESC, id DESC LIMIT ?2"
            ))
            .db()?;
        let values = [
            from.map(str::to_owned).into(),
            rusqlite::types::Value::Integer(limit as i64),
            query.to_ascii_lowercase().into(),
            account.to_owned().into(),
        ]
        .into_iter()
        .chain(terms.iter().cloned().map(rusqlite::types::Value::Text));
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), |r| {
                Ok((
                    row_to_mail(r)?,
                    r.get::<_, bool>(10)?,
                    r.get::<_, usize>(11)?,
                ))
            })
            .db()?
            .collect::<rusqlite::Result<Vec<_>>>()
            .db()?;
        let full = |phrase: bool, hits| phrase || hits == terms.len();
        let partial = rows
            .first()
            .is_some_and(|(_, phrase, hits)| !full(*phrase, *hits));
        let mails = rows
            .into_iter()
            .filter(|(_, phrase, hits)| partial || full(*phrase, *hits))
            .map(|(mail, _, _)| mail)
            .collect();
        Ok(MailSearchResults { mails, partial })
    }

    /// Distinct `(address, name)` pairs occurring in the stored
    /// mailbox of `account`: every sender plus every address in a `to` list (with
    /// an empty name). Together with the contacts table this is the
    /// canonical set the desensitize mapper is built from — see
    /// `AddressMapper::build` in `hatch-core`.
    pub fn participants(&self, account: &str) -> Result<Vec<(String, String)>> {
        let conn = self.db.conn();
        let mut out: Vec<(String, String)> = Vec::new();
        let mut st = conn
            .prepare("SELECT DISTINCT from_addr, from_name FROM mail_messages WHERE lower(account) = lower(?1)")
            .db()?;
        let rows = st
            .query_map(params![account], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .db()?;
        for row in rows {
            out.push(row.db()?);
        }
        let mut st = conn
            .prepare("SELECT DISTINCT to_addrs FROM mail_messages WHERE lower(account) = lower(?1)")
            .db()?;
        let rows = st
            .query_map(params![account], |r| r.get::<_, String>(0))
            .db()?;
        for row in rows {
            let addrs: Vec<String> = serde_json::from_str(&row.db()?).unwrap_or_default();
            for a in addrs {
                out.push((a, String::new()));
            }
        }
        Ok(out)
    }

    pub fn cursor(&self, account: &str) -> Result<Option<u32>> {
        self.db
            .conn()
            .query_row("SELECT last_uid FROM mail_cursor WHERE account = ?1", params![account], |r| r.get::<_, i64>(0))
            .optional()
            .db()
            .map(|o| o.map(|u| u as u32))
    }

    pub fn set_cursor(&self, account: &str, uid: u32) -> Result<()> {
        self.db
            .conn()
            .execute(
                "INSERT INTO mail_cursor(account, last_uid) VALUES(?1, ?2)
                 ON CONFLICT(account) DO UPDATE SET last_uid = MAX(last_uid, excluded.last_uid)",
                params![account, uid as i64],
            )
            .db()?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/mail/repo.rs"]
mod tests;
