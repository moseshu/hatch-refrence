use super::*;
use crate::types::{ChatMessage, ToolSpec};

#[test]
fn body_shapes_tool_roundtrip() {
    let p = OpenAiCompatible::new("ds", "https://api.example.com/v1/", "m", "secret".into());
    assert!(!format!("{p:?}").contains("secret"));
    let mut req = ChatRequest::new(vec![
        ChatMessage::system("s"),
        ChatMessage::user("u"),
        ChatMessage::assistant_tools("", vec![ToolCall { id: "c1".into(), name: "t".into(), arguments: json!({"q": 1}) }]),
        ChatMessage::tool("c1", "out"),
    ]);
    req.tools.push(ToolSpec { name: "t".into(), description: "d".into(), parameters: json!({"type":"object"}) });
    req.json_mode = true;
    req.max_tokens = Some(800);
    req.reasoning_effort = Some("low".into());
    let b = p.build_body(&req);
    assert_eq!(b["reasoning_effort"], "low");
    assert_eq!(b["messages"][2]["content"], Value::Null);
    assert_eq!(b["messages"][2]["tool_calls"][0]["function"]["arguments"], "{\"q\":1}");
    assert_eq!(b["messages"][3]["tool_call_id"], "c1");
    assert_eq!(b["tools"][0]["function"]["name"], "t");
    assert_eq!(b["response_format"]["type"], "json_object");
    assert_eq!(b["max_tokens"], 800);
    assert_eq!(p.base_url, "https://api.example.com/v1");
}


#[test]
fn parses_tool_calls_and_cached_usage() {
    let v = json!({
        "model": "deepseek-chat",
        "choices": [{"message": {"content": null, "tool_calls": [
            {"id": "x", "type": "function", "function": {"name": "memory_search", "arguments": "{\"query\":\"老板\"}"}},
            {"id": "y", "type": "function", "function": {"name": "bad", "arguments": "{oops"}}
        ]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 64}}
    });
    let r = OpenAiCompatible::parse_response(&v).unwrap();
    assert_eq!(r.content, None);
    assert_eq!(r.tool_calls[0].arguments["query"], "老板");
    assert_eq!(r.tool_calls[1].arguments["_unparsed"], "{oops");
    assert_eq!(r.usage, Usage { prompt_tokens: 100, completion_tokens: 7, cached_tokens: 64, reasoning_tokens: 0 });
    assert!(OpenAiCompatible::parse_response(&json!({})).is_err());
}

#[test]
fn empty_answer_truncated_by_reasoning_is_an_error() {
    let v = json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": ""}}],
        "usage": {"prompt_tokens": 17, "completion_tokens": 30,
                  "completion_tokens_details": {"reasoning_tokens": 30}}
    });
    let e = OpenAiCompatible::parse_response(&v).unwrap_err();
    assert!(e.message.contains("reasoning_tokens=30"), "{}", e.message);
    assert_eq!(e.usage, Some(Usage {
        prompt_tokens: 17,
        completion_tokens: 30,
        reasoning_tokens: 30,
        ..Default::default()
    }));
    let partial = json!({"choices": [{"finish_reason": "length", "message": {"content": "部分"}}]});
    assert!(OpenAiCompatible::parse_response(&partial).unwrap_err().is_truncated());
}
