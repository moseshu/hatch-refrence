use super::*;
use crate::types::ToolCall;
use serde_json::json;

#[test]
fn replays_text_tools_and_done() {
    let mut r = ChatResponse::text("你好");
    r.tool_calls.push(ToolCall { id: "1".into(), name: "memory_search".into(), arguments: json!({}) });
    let mut c = Collected::default();
    emit_response(&r, &mut c.sink());
    assert_eq!(c.text(), "你好");
    assert_eq!(c.events.last(), Some(&StreamEvent::Done));
    assert!(c.events.contains(&StreamEvent::ToolCallStarted { name: "memory_search".into() }));
}
