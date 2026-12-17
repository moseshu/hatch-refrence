use super::*;
use crate::provider::sse::SseParser;
use crate::provider::AnthropicMessages;
use crate::stream::Collected;
use serde_json::json;

#[test]
fn stream_equals_buffered() {
    let events = [
        json!({"type": "message_start", "message": {"model": "m", "usage": {"input_tokens": 10, "cache_read_input_tokens": 90, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "好"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "的"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "t1", "name": "calendar_list", "input": {}}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"da"}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "ys\": 1}"}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 3}}),
        json!({"type": "message_stop"}),
    ];
    let sse: String = events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect();
    let mut c = Collected::default();
    let mut st = AnthropicStreamState::default();
    let mut sink = c.sink();
    for ev in SseParser::new().push(sse.as_bytes()) {
        if !st.on_event(&serde_json::from_str(&ev.data).unwrap(), &mut sink).unwrap() {
            break;
        }
    }
    let r = st.finish(&mut sink).unwrap();
    drop(sink);
    let buffered = AnthropicMessages::parse_response(&json!({"model": "m", "content": [
        {"type": "text", "text": "好的"},
        {"type": "tool_use", "id": "t1", "name": "calendar_list", "input": {"days": 1}}],
        "usage": {"input_tokens": 10, "output_tokens": 3, "cache_read_input_tokens": 90}}))
    .unwrap();
    assert_eq!(r, buffered);
    assert_eq!(c.text(), "好的");
    assert!(c.events.contains(&StreamEvent::ToolCallStarted { name: "calendar_list".into() }));
}
