use super::*;
use crate::provider::sse::SseParser;
use crate::stream::Collected;
use serde_json::json;

fn run(sse: &str) -> (Result<ChatResponse, LlmError>, Collected) {
    let mut c = Collected::default();
    let mut st = ResponsesStreamState::default();
    let mut sink = c.sink();
    for ev in SseParser::new().push(sse.as_bytes()) {
        if !st.on_event(&serde_json::from_str(&ev.data).unwrap(), &mut sink).unwrap() {
            break;
        }
    }
    let r = st.finish(&mut sink);
    drop(sink);
    (r, c)
}

#[test]
fn deltas_and_completed_response_agree_with_buffered() {
    let full = json!({"model": "m", "status": "completed", "output": [
        {"type": "message", "content": [{"type": "output_text", "text": "你好"}]},
        {"type": "function_call", "call_id": "c1", "name": "memory_search", "arguments": "{\"query\":\"x\"}"}],
        "usage": {"input_tokens": 5, "output_tokens": 7, "output_tokens_details": {"reasoning_tokens": 3}}});
    let sse = format!(
        "event: response.output_text.delta\ndata: {}\n\nevent: response.output_text.delta\ndata: {}\n\n\
             event: response.output_item.added\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
        json!({"type": "response.output_text.delta", "delta": "你"}),
        json!({"type": "response.output_text.delta", "delta": "好"}),
        json!({"type": "response.output_item.added", "item": {"type": "function_call", "name": "memory_search"}}),
        json!({"type": "response.completed", "response": full}),
    );
    let (r, c) = run(&sse);
    assert_eq!(r.unwrap(), OpenAiResponses::parse_response(&full).unwrap());
    assert_eq!(c.text(), "你好");
    assert!(c.events.contains(&StreamEvent::ToolCallStarted { name: "memory_search".into() }));
    assert_eq!(c.events.last(), Some(&StreamEvent::Done));
}

#[test]
fn without_completed_event_deltas_are_used_and_errors_surface() {
    let sse = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type": "response.output_text.delta", "delta": "片段"}),
        json!({"type": "response.output_item.done", "item": {"type": "function_call", "call_id": "k", "name": "t", "arguments": "{}"}}),
    );
    let (r, _) = run(&sse);
    let r = r.unwrap();
    assert_eq!(r.content.as_deref(), Some("片段"));
    assert_eq!(r.tool_calls[0].id, "k");
    let mut st = ResponsesStreamState::default();
    let mut sink = |_e: StreamEvent| {};
    assert!(st.on_event(&json!({"type": "response.failed", "response": {"error": {"message": "x"}}}), &mut sink).is_err());
}

#[test]
fn explicit_incomplete_event_cannot_release_an_accumulated_call() {
    let mut state = ResponsesStreamState::default();
    let mut sink = |_event| {};
    state.on_event(&json!({"type": "response.output_item.done", "item": {
        "type": "function_call", "name": "fs_write", "arguments": "{}"
    }}), &mut sink).unwrap();
    let error = state.on_event(&json!({"type": "response.incomplete", "response": {
        "incomplete_details": {"reason": "max_output_tokens"}, "usage": {"output_tokens": 4000}
    }}), &mut sink).unwrap_err();
    assert!(error.is_truncated());
    assert_eq!(error.usage.unwrap().completion_tokens, 4000);
}
