use super::*;
use std::io::Cursor;

#[test]
fn parses_request_and_rejects_chunked_and_oversized() {
    let req = parse_request(&mut Cursor::new(
        b"POST /responses HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}".as_slice(),
    ))
    .unwrap();
    assert_eq!(
        (req.method.as_str(), req.path.as_str()),
        ("POST", "/responses")
    );
    assert_eq!(req.body, b"{}");
    assert!(parse_request(&mut Cursor::new(
        b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".as_slice()
    ))
    .is_err());
    let big = format!(
        "POST /x HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY_BYTES + 1
    );
    assert!(parse_request(&mut Cursor::new(big.as_bytes())).is_err());
}

#[test]
fn chunked_round_trip() {
    let mut out = Vec::new();
    write_chunked_head(
        &mut out,
        200,
        "OK",
        &[("Content-Type".into(), "text/event-stream".into())],
    )
    .unwrap();
    write_chunk(&mut out, b"data: 1\n\n").unwrap();
    write_chunk(&mut out, b"data: 2\n\n").unwrap();
    end_chunks(&mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(text.contains("Transfer-Encoding: chunked\r\n"));
    assert!(text.contains("\r\n9\r\ndata: 1\n\n\r\n"));
    assert!(text.ends_with("0\r\n\r\n"));
}
