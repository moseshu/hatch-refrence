use super::*;

#[test]
fn multiline_data_events_comments_and_crlf() {
    let mut p = SseParser::new();
    let evs = p.push(b": keep-alive\r\nevent: message_start\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata: [DONE]\n\n");
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].event.as_deref(), Some("message_start"));
    assert_eq!(evs[0].data, "{\"a\":\n1}");
    assert_eq!(evs[1], SseEvent { event: None, data: "[DONE]".into() });
}

#[test]
fn split_anywhere_including_inside_utf8() {
    let raw = "data: {\"t\":\"你好\"}\n\ndata: x\n\n".as_bytes();
    let mut p = SseParser::new();
    let mut got = Vec::new();
    for b in raw {
        got.extend(p.push(std::slice::from_ref(b)));
    }
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].data, "{\"t\":\"你好\"}");
    // Unterminated trailing event is flushed by finish().
    let mut p = SseParser::new();
    assert!(p.push(b"data: tail").is_empty());
    assert_eq!(p.finish().unwrap().data, "tail");
    assert!(p.finish().is_none());
}
