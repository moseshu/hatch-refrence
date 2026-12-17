use super::*;

#[test]
fn constructors() {
    let m = ChatMessage::tool("c1", "ok");
    assert_eq!(m.role, Role::Tool);
    assert_eq!(m.tool_call_id.as_deref(), Some("c1"));
    assert_eq!(m.text_content(), "ok");
    assert_eq!(Role::parse("assistant"), Some(Role::Assistant));
    let json = serde_json::to_string(&ChatMessage::user("hi")).unwrap();
    assert!(!json.contains("tool_calls"));
    assert!(json.contains("\"content\":[{\"type\":\"text\",\"value\":\"hi\"}]"), "{json}");
}

#[test]
fn content_parts_and_text_view() {
    let m = ChatMessage::user("see this").with_image("aGVsbG8=", "image/png");
    assert_eq!(m.text_content(), "see this");
    assert!(m.has_images());
    assert_eq!(m.images().collect::<Vec<_>>(), vec![("aGVsbG8=", "image/png")]);
    assert!(!ChatMessage::user("plain").has_images());
    let tool = ChatMessage::tool_with_image("c9", "shot saved", "eHk=", "image/png");
    assert_eq!(tool.tool_call_id.as_deref(), Some("c9"));
    assert_eq!(tool.text_content(), "shot saved");
    assert_eq!(tool.images().count(), 1);
}

#[test]
fn stored_content_round_trips() {
    // Text-only messages keep the historical plain-text format.
    let plain = ChatMessage::user("hello");
    assert_eq!(plain.encode_content(), "hello");
    assert_eq!(ChatMessage::decode_content(Role::User, "hello").text_content(), "hello");
    // Messages with images go through the JSON envelope.
    let shot = ChatMessage::tool_with_image("c1", "截图已保存：/tmp/a.png", "aGVsbG8=", "image/png");
    let stored = shot.encode_content();
    assert!(stored.contains("\"v\":1"), "{stored}");
    let back = ChatMessage::decode_content(Role::Tool, &stored);
    assert_eq!(back.text_content(), "截图已保存：/tmp/a.png");
    assert_eq!(back.images().collect::<Vec<_>>(), vec![("aGVsbG8=", "image/png")]);
    // Empty content stays empty; unknown JSON stays plain text.
    assert_eq!(ChatMessage::decode_content(Role::User, "").text_content(), "");
    assert_eq!(
        ChatMessage::decode_content(Role::User, "{\"v\":9,\"parts\":[]}").text_content(),
        "{\"v\":9,\"parts\":[]}"
    );
}
