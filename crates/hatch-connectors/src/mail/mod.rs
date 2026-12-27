//! Mail connectors.

pub mod fixture;
pub mod gmail;
pub(crate) mod gmail_parse;
pub mod imap;
pub mod mime;
pub mod parse;
pub mod repo;
pub mod smtp;
mod sent_read;

pub use repo::{MailRepo, StoredMail};

use hatch_core::time::Timestamp;
use hatch_core::Result;
use serde::{Deserialize, Serialize};

/// A received mail after MIME parsing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParsedMail {
    pub uid: Option<u32>,
    pub message_id: String,
    pub from_addr: String,
    pub from_name: String,
    pub to: Vec<String>,
    pub subject: String,
    pub sent_at: Option<Timestamp>,
    pub body: String,
}

/// A mail to be delivered. Recipients are always set by code, never by a model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutgoingMail {
    pub from: String,
    pub to: Vec<String>,
    pub subject: String,
    pub body: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
}

/// Where new mail comes from.
pub trait MailSource {
    /// Whose mail this is; what it brings is stored and read under this.
    fn account(&self) -> String;
    /// The mailbox the UIDs count in, when the account alone does not say.
    fn cursor_key(&self) -> String {
        self.account()
    }
    /// Mails with UID greater than `after_uid` (or recent ones when `None`), at most `limit`, oldest first.
    fn fetch_new(&mut self, after_uid: Option<u32>, limit: usize) -> Result<Vec<ParsedMail>>;
}

/// Where outgoing mail goes. Returns the Message-ID that was sent.
pub trait MailSender: Send + Sync {
    /// Err when nothing could be sent as things are configured now. Local:
    /// asks nobody.
    fn ready(&self) -> Result<()> {
        Ok(())
    }
    fn send(&self, mail: &OutgoingMail) -> Result<String>;
    /// Read an already sent message; unsupported providers must not claim success.
    fn read_sent(&self, _message_id: &str) -> Result<ParsedMail> {
        Err(hatch_core::Error::Connector("发送服务不支持独立回读".into()))
    }
}
