use super::*;
use crate::types::ChatMessage;


#[test]
fn merges_tool_results_and_lifts_system() {
    let p = AnthropicMessages::new("a", "https://x", "m", "k".into());
    let req = ChatRequest::new(vec![
        ChatMessage::system("rules"),
        ChatMessage::user("q"),
        ChatMessage::assistant_tools("thinking", vec![
            ToolCall { id: "1".into(), name: "a".into(), arguments: json!({}) },
            ToolCall { id: "2".into(), name: "b".into(), arguments: json!({}) },
        ]),
        ChatMessage::tool("1", "r1"),
        ChatMessage::tool("2", "r2"),
    ]);
    let b = p.build_body(&req);
    assert_eq!(b["system"], "rules");
    assert_eq!(b["messages"].as_array().unwrap().len(), 3);
    assert_eq!(b["messages"][1]["content"].as_array().unwrap().len(), 3);
    assert_eq!(b["messages"][2]["content"][1]["tool_use_id"], "2");
    assert_eq!(b["max_tokens"], 1024);
}

#[test]
fn cache_ttl_adds_ephemeral_cache_control() {
    let p = AnthropicMessages::new("a", "https://x", "m", "k".into());
    let mut req = ChatRequest::new(vec![ChatMessage::system("rules"), ChatMessage::user("q")]);
    req.cache_ttl_secs = Some(300);
    let b = p.build_body(&req);
    assert_eq!(b["system"][0]["cache_control"]["ttl"], "5m");
    assert_eq!(b["system"][0]["cache_control"]["type"], "ephemeral");
    req.cache_ttl_secs = Some(3600);
    assert_eq!(p.build_body(&req)["system"][0]["cache_control"]["ttl"], "1h");
    // No TTL: system stays the plain joined string.
    req.cache_ttl_secs = None;
    assert_eq!(p.build_body(&req)["system"], "rules");
    // No system prompt: the TTL lands on the last user text block.
    let mut req2 = ChatRequest::new(vec![ChatMessage::user("q")]);
    req2.cache_ttl_secs = Some(300);
    let b2 = p.build_body(&req2);
    assert_eq!(b2["messages"][0]["content"][0]["cache_control"]["ttl"], "5m");
    assert_eq!(cache_ttl_label(61), "5m");
    assert_eq!(cache_ttl_label(3600), "1h");
}

#[test]
fn parses_blocks() {
    let v = json!({"model": "m", "content": [
        {"type": "text", "text": "好的"},
        {"type": "tool_use", "id": "t1", "name": "calendar_list", "input": {"days": 1}}],
        "usage": {"input_tokens": 10, "output_tokens": 3, "cache_read_input_tokens": 90}});
    let r = AnthropicMessages::parse_response(&v).unwrap();
    assert_eq!(r.content.as_deref(), Some("好的"));
    assert_eq!(r.tool_calls[0].arguments["days"], 1);
    assert_eq!(r.usage.prompt_tokens, 100);
    assert_eq!(r.usage.cached_tokens, 90);
}
