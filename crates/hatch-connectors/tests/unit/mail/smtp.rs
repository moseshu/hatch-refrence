use super::*;
use std::io::Cursor;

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

#[test]
fn submission_dialogue() {
    let server = "220 smtp ready\r\n250-hello\r\n250-AUTH LOGIN\r\n250 8BITMIME\r\n334 VXNlcm5hbWU6\r\n334 UGFzc3dvcmQ6\r\n235 ok\r\n250 ok\r\n250 ok\r\n354 go\r\n250 queued\r\n221 bye\r\n";
    let mut c = SmtpClient::new(Scripted { input: Cursor::new(server.as_bytes().to_vec()), written: vec![] }).unwrap();
    c.submit("me@126.com", "code", "me@126.com", &["a@b.com".into()], "Subject: x\r\n\r\n.hidden\r\n").unwrap();
    let w = String::from_utf8(c.stream.get_ref().written.clone()).unwrap();
    assert!(w.contains("RCPT TO:<a@b.com>\r\n"));
    assert!(w.contains("\r\n..hidden"));
    assert!(w.contains("\r\n.\r\n"));
    assert!(w.contains(&B64.encode("code")));
}

#[test]
fn auth_failure_is_reported_without_password() {
    let server = "220 hi\r\n250 hello\r\n334 a\r\n334 b\r\n535 bad\r\n";
    let mut c = SmtpClient::new(Scripted { input: Cursor::new(server.as_bytes().to_vec()), written: vec![] }).unwrap();
    let e = c.submit("u", "secret-pass", "u", &["x@y".into()], "x").unwrap_err().to_string();
    assert!(e.contains("authentication failed"));
    assert!(!e.contains("secret-pass"));
}
