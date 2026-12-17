use super::*;
#[test]
fn strips_helper_marker_line_from_body() {
    use base64::Engine;
    let raw = b"From: me@example.com\r\nTo: you@example.com\r\nSubject: hi\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n--- decoded text/plain part ---\r\nhello body";
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let text = format!(r#"{{"id":"m1","labelIds":["SENT"],"raw":"{encoded}"}}"#);
    let mail = parse_gmail_sent(&text, "m1").unwrap();
    assert_eq!(mail.body.trim_end(), "hello body");
    // A body without the marker is untouched.
    let raw2 = b"From: me@example.com\r\nTo: you@example.com\r\nSubject: hi\r\n\r\nplain body";
    let encoded2 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw2);
    let text2 = format!(r#"{{"id":"m2","labelIds":["SENT"],"raw":"{encoded2}"}}"#);
    let mail2 = parse_gmail_sent(&text2, "m2").unwrap();
    assert_eq!(mail2.body.trim_end(), "plain body");
}

#[test]
fn refuses_wrong_id_or_unsent_message() {
    assert!(
        parse_gmail_sent(r#"{"id":"other","labelIds":["SENT"],"raw":""}"#, "wanted").is_err()
    );
    assert!(
        parse_gmail_sent(r#"{"id":"wanted","labelIds":["DRAFT"],"raw":""}"#, "wanted").is_err()
    );
}
