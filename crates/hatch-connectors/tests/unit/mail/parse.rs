use super::*;

#[test]
fn parses_gbk_encoded_subject_and_body() {
    // "会议通知" in GBK, base64 encoded-word; body in GBK quoted-printable.
    let raw = b"From: =?GBK?B?1cXI/Q==?= <ZhangSan@Corp.com>\r\n\
To: me@126.com\r\n\
Subject: =?GBK?B?u+HS6c2o1qo=?=\r\n\
Date: Tue, 3 Nov 2026 09:00:00 +0800\r\n\
Message-ID: <m1@corp.com>\r\n\
Content-Type: text/plain; charset=GBK\r\n\
Content-Transfer-Encoding: quoted-printable\r\n\
\r\n\
=C3=F7=CC=EC=BF=AA=BB=E1\r\n";
    let m = parse_rfc822(raw, Some(7)).unwrap();
    assert_eq!(m.subject, "会议通知");
    assert_eq!(m.from_name, "张三");
    assert_eq!(m.from_addr, "zhangsan@corp.com");
    assert_eq!(m.message_id, "<m1@corp.com>");
    assert!(m.body.contains("明天开会"), "{}", m.body);
    assert_eq!(m.uid, Some(7));
    assert_eq!(hatch_core::time::to_rfc3339(&m.sent_at.unwrap()), "2026-11-03T01:00:00Z");
}

#[test]
fn synthesises_missing_message_id() {
    let m = parse_rfc822(b"From: a@b.c\r\nSubject: x\r\n\r\nhi\r\n", None).unwrap();
    assert!(m.message_id.ends_with("@hatch.generated>"));
}
