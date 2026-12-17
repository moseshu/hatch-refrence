use super::*;
use crate::types::{ChatMessage, ToolSpec};

#[test]
fn body_maps_instructions_items_and_options() {
    let p = OpenAiResponses::new("r", "https://api.example.com/v1/", "m", "secret".into());
    assert!(!format!("{p:?}").contains("secret"));
    let mut req = ChatRequest::new(vec![
        ChatMessage::system("规则"),
        ChatMessage::user("查一下"),
        ChatMessage::assistant_tools("", vec![ToolCall { id: "c1".into(), name: "t".into(), arguments: json!({"q": 1}) }]),
        ChatMessage::tool("c1", "结果"),
    ]);
    req.tools.push(ToolSpec { name: "t".into(), description: "d".into(), parameters: json!({"type": "object"}) });
    req.max_tokens = Some(200);
    req.reasoning_effort = Some("low".into());
    req.json_mode = true;
    let b = p.build_body(&req);
    assert_eq!(b["instructions"], "规则");
    // json_mode is on and no input message mentions JSON, so the
    // provider appends the JSON instruction to the last user message.
    assert_eq!(
        b["input"][0],
        json!({"role": "user", "content": "查一下\n请以 JSON 对象回复。"})
    );
    assert_eq!(b["input"][1]["type"], "function_call");
    assert_eq!(b["input"][1]["arguments"], "{\"q\":1}");
    assert_eq!(b["input"][2], json!({"type": "function_call_output", "call_id": "c1", "output": "结果"}));
    assert_eq!(b["tools"][0]["strict"], false);
    assert_eq!(b["max_output_tokens"], 200);
    assert_eq!(b["reasoning"]["effort"], "low");
    assert_eq!(b["text"]["format"]["type"], "json_object");
    assert_eq!(b["store"], false);
}


#[test]
fn parses_text_calls_usage_and_skips_reasoning() {
    let v = json!({"model": "m", "status": "completed", "output": [
        {"type": "reasoning", "summary": []},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "好的"}]},
        {"type": "function_call", "call_id": "call_9", "name": "calendar_list", "arguments": "{\"days\":2}"}],
        "usage": {"input_tokens": 50, "output_tokens": 20,
                  "input_tokens_details": {"cached_tokens": 32}, "output_tokens_details": {"reasoning_tokens": 12}}});
    let r = OpenAiResponses::parse_response(&v).unwrap();
    assert_eq!(r.content.as_deref(), Some("好的"));
    assert_eq!(r.tool_calls[0].id, "call_9");
    assert_eq!(r.tool_calls[0].arguments["days"], 2);
    assert_eq!(r.usage, Usage { prompt_tokens: 50, completion_tokens: 20, cached_tokens: 32, reasoning_tokens: 12 });
}

#[test]
fn incomplete_without_answer_is_truncation() {
    let v = json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"},
                   "output": [{"type": "reasoning", "summary": []}],
                   "usage": {"output_tokens": 64, "output_tokens_details": {"reasoning_tokens": 64}}});
    let e = OpenAiResponses::parse_response(&v).unwrap_err();
    assert!(e.message.contains("max_output_tokens") && e.message.contains("reasoning_tokens=64"), "{}", e.message);
}

#[test]
fn incomplete_response_discards_partial_text_and_every_tool_call() {
    let v = json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"},
        "output": [
            {"type": "message", "content": [{"type": "output_text", "text": "partial"}]},
            {"type": "function_call", "name": "fs_write", "arguments": "{\"path\":\"out.html\",\"content\":\"<html"},
            {"type": "function_call", "name": "fs_write", "arguments": {"path": "other.html", "content": "complete"}}
        ],
        "usage": {"output_tokens": 4000}
    });
    let error = OpenAiResponses::parse_response(&v).unwrap_err();
    assert!(error.is_truncated());
    assert_eq!(error.usage.unwrap().completion_tokens, 4000);
}

#[test]
fn temperature_rejected_matches_only_400_naming_temperature() {
    let temp_400 = LlmError::permanent(
        "HTTP 400: {\"error\":{\"message\":\"Unsupported parameter: 'temperature' is not supported with this model.\",\"type\":\"rix_api_error\",\"param\":\"temperature\",\"code\":\"invalid_request_error\"}}",
    );
    assert!(temperature_rejected(&temp_400));
    assert!(!temperature_rejected(&LlmError::permanent(
        "HTTP 400: {\"error\":{\"message\":\"bad input\"}}"
    )));
    assert!(!temperature_rejected(&LlmError::permanent(
        "HTTP 500: temperature spike"
    )));
    assert!(!temperature_rejected(&LlmError::transient(
        "transport: connection reset"
    )));
}
