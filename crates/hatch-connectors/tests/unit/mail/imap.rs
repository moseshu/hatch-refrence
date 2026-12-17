use super::*;
use std::io::Cursor;

/// Replays a canned server transcript and records what the client wrote.
struct Scripted {
    input: Cursor<Vec<u8>>,
    written: Vec<u8>,
}

impl Read for Scripted {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.input.read(buf)
    }
}

impl Write for Scripted {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.written.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn mail(uid: u32, subject: &str) -> String {
    format!("From: Boss <boss@corp.com>\r\nTo: me@126.com\r\nSubject: {subject}\r\nMessage-ID: <m{uid}@corp.com>\r\n\r\nbody {uid}\r\n")
}

#[test]
fn full_fetch_transcript_with_literals_and_id() {
    let m5 = mail(5, "weekly");
    let m9 = mail(9, "urgent");
    let server = format!(
        "* OK IMAP ready\r\n\
             h1 OK LOGIN completed\r\n\
             * ID NIL\r\nh2 OK ID completed\r\n\
             * 12 EXISTS\r\n* OK [UIDVALIDITY 1]\r\nh3 OK [READ-WRITE] SELECT completed\r\n\
             * SEARCH 4 5 9\r\nh4 OK SEARCH completed\r\n\
             * 2 FETCH (UID 5 BODY[] {{{}}}\r\n{})\r\nh5 OK FETCH completed\r\n\
             * 3 FETCH (UID 9 BODY[] {{{}}}\r\n{})\r\nh6 OK FETCH completed\r\n\
             * BYE\r\nh7 OK LOGOUT completed\r\n",
        m5.len(), m5, m9.len(), m9
    );
    let stream = Scripted { input: Cursor::new(server.into_bytes()), written: vec![] };
    let src = ImapSource::new(
        ImapConfig { host: "imap.126.com".into(), port: 993, username: "me@126.com".into(), mailbox: "INBOX".into(), send_id: true },
        "app-code\"x".into(),
    );
    let now = hatch_core::time::now();
    let mails = src.fetch_over(stream, Some(4), 10, &now).unwrap();
    assert_eq!(mails.len(), 2);
    assert_eq!(mails[0].uid, Some(5));
    assert_eq!(mails[1].subject, "urgent");
    assert_eq!(mails[1].message_id, "<m9@corp.com>");
    assert!(ImapConfig::needs_id("imap.126.com"));
}

#[test]
fn writes_quoted_login_and_peek() {
    let server = "* OK hi\r\nh1 OK\r\nh2 OK\r\n* SEARCH\r\nh3 OK\r\nh4 OK\r\n";
    let mut s = ImapSession::new(Scripted { input: Cursor::new(server.as_bytes().to_vec()), written: vec![] }).unwrap();
    s.login("me@126.com", "p\"w").unwrap();
    s.select("INBOX").unwrap();
    assert!(s.uid_search("UID 1:*").unwrap().is_empty());
    s.logout().unwrap();
    let w = String::from_utf8(s.stream.get_ref().written.clone()).unwrap();
    assert!(w.contains("h1 LOGIN \"me@126.com\" \"p\\\"w\"\r\n"));
    assert!(w.contains("h3 UID SEARCH UID 1:*"));
}

#[test]
fn surfaces_unsafe_login_rejection() {
    let server = "* OK hi\r\nh1 OK\r\nh2 NO SELECT Unsafe Login. Please contact kefu@188.com for help\r\n";
    let mut s = ImapSession::new(Scripted { input: Cursor::new(server.as_bytes().to_vec()), written: vec![] }).unwrap();
    s.login("a", "b").unwrap();
    let e = s.select("INBOX").unwrap_err().to_string();
    assert!(e.contains("Unsafe Login"));
    assert_eq!(literal_len("* 1 FETCH (BODY[] {42}\r\n"), Some(42));
    assert_eq!(literal_len("* OK done\r\n"), None);
}
