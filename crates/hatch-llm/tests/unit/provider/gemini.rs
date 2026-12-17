use super::*;
use crate::types::{ChatMessage, ToolSpec};

#[test]
fn body_maps_roles_tools_and_config() {
    let g = Gemini::new("g", "", "models/gemini-x", "secret".into());
    assert!(!format!("{g:?}").contains("secret"));
    assert_eq!(g.url("generateContent"), "https://generativelanguage.googleapis.com/v1beta/models/gemini-x:generateContent");
    let mut req = ChatRequest::new(vec![
        ChatMessage::system("规则"),
        ChatMessage::user("今天有什么会"),
        ChatMessage::assistant_tools("", vec![
            ToolCall { id: "gemini_call_0~sig~SIGDATA".into(), name: "calendar_list".into(), arguments: json!({"days": 1}) },
        ]),
        ChatMessage::tool("gemini_call_0~sig~SIGDATA", "无会议"),
    ]);
    req.tools.push(ToolSpec {
        name: "calendar_list".into(),
        description: "d".into(),
        parameters: json!({"type": "object", "additionalProperties": false, "$schema": "x",
            "properties": {"default": {"type": "string", "default": "a"}, "days": {"type": "integer"}}}),
    });
    req.max_tokens = Some(200);
    req.json_mode = true;
    req.reasoning_effort = Some("low".into());
    let b = g.build_body(&req);
    assert_eq!(b["systemInstruction"]["parts"][0]["text"], "规则");
    assert_eq!(b["contents"][1]["role"], "model");
    assert_eq!(b["contents"][1]["parts"][0]["thoughtSignature"], "SIGDATA");
    assert!(b["contents"][1]["parts"][0]["functionCall"].get("id").is_none(), "synthesized ids are not sent");
    assert_eq!(b["contents"][2]["parts"][0]["functionResponse"]["name"], "calendar_list");
    let params = &b["tools"][0]["functionDeclarations"][0]["parameters"];
    assert!(params.get("additionalProperties").is_none() && params.get("$schema").is_none());
    assert!(params["properties"].get("default").is_some(), "property names survive");
    assert!(params["properties"]["default"].get("default").is_none());
    assert_eq!(b["generationConfig"]["maxOutputTokens"], 200);
    assert_eq!(b["generationConfig"]["responseMimeType"], "application/json");
    assert_eq!(b["generationConfig"]["thinkingConfig"]["thinkingBudget"], 1024);
}


#[test]
fn parses_text_calls_signature_and_usage() {
    let v = json!({"modelVersion": "gemini-x", "candidates": [{"finishReason": "STOP", "content": {"role": "model", "parts": [
        {"text": "思考中", "thought": true},
        {"text": "好的"},
        {"functionCall": {"name": "memory_search", "args": {"query": "老板"}}, "thoughtSignature": "S1"}]}}],
        "usageMetadata": {"promptTokenCount": 40, "candidatesTokenCount": 6, "thoughtsTokenCount": 10, "cachedContentTokenCount": 8}});
    let r = Gemini::parse_response(&v).unwrap();
    assert_eq!(r.content.as_deref(), Some("好的"));
    assert_eq!(r.tool_calls[0].id, "gemini_call_0~sig~S1");
    assert_eq!(r.tool_calls[0].arguments["query"], "老板");
    assert_eq!(r.usage, Usage { prompt_tokens: 40, completion_tokens: 16, cached_tokens: 8, reasoning_tokens: 10 });
}

#[test]
fn empty_answers_explain_why() {
    let max = json!({"candidates": [{"finishReason": "MAX_TOKENS", "content": {"parts": []}}],
                     "usageMetadata": {"thoughtsTokenCount": 64}});
    assert!(Gemini::parse_response(&max).unwrap_err().message.contains("MAX_TOKENS"));
    let safety = json!({"candidates": [{"finishReason": "SAFETY"}]});
    assert!(Gemini::parse_response(&safety).unwrap_err().message.contains("SAFETY"));
    let blocked = json!({"promptFeedback": {"blockReason": "OTHER"}});
    assert!(Gemini::parse_response(&blocked).unwrap_err().message.contains("blocked"));
}
