use super::*;
use crate::provider::sse::SseParser;
use crate::provider::OpenAiCompatible;
use crate::stream::Collected;
use serde_json::json;

fn run(sse: &str) -> (Result<ChatResponse, LlmError>, Collected) {
    let mut c = Collected::default();
    let mut st = ChatStreamState::default();
    let mut sink = c.sink();
    for ev in SseParser::new().push(sse.as_bytes()) {
        if ev.data == "[DONE]" {
            break;
        }
        st.on_chunk(&serde_json::from_str(&ev.data).unwrap(), &mut sink).unwrap();
    }
    let r = st.finish(&mut sink);
    drop(sink);
    (r, c)
}

#[test]
fn stream_equals_buffered_text_tools_and_usage() {
    let sse = concat!(
        "data: {\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"你\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"好\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"memory_search\",\"arguments\":\"{\\\"que\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"ry\\\":\\\"老板\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":9,\"completion_tokens_details\":{\"reasoning_tokens\":4}}}\n\n",
        "data: [DONE]\n\n"
    );
    let (r, c) = run(sse);
    let r = r.unwrap();
    let buffered = OpenAiCompatible::parse_response(&json!({
        "model": "m",
        "choices": [{"finish_reason": "tool_calls", "message": {"content": "你好", "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "memory_search", "arguments": "{\"query\":\"老板\"}"}}]}}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 9, "completion_tokens_details": {"reasoning_tokens": 4}}
    }))
    .unwrap();
    assert_eq!(r, buffered);
    assert_eq!(c.text(), "你好");
    assert!(c.events.contains(&StreamEvent::ToolCallStarted { name: "memory_search".into() }));
    assert_eq!(c.events.last(), Some(&StreamEvent::Done));
}

#[test]
fn empty_truncated_stream_is_an_error() {
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":30,\"completion_tokens_details\":{\"reasoning_tokens\":30}}}\n\n"
    );
    let (r, _) = run(sse);
    let error = r.unwrap_err();
    assert!(error.message.contains("reasoning_tokens=30"));
    assert_eq!(error.usage, Some(Usage {
        prompt_tokens: 17,
        completion_tokens: 30,
        reasoning_tokens: 30,
        ..Default::default()
    }));
}
