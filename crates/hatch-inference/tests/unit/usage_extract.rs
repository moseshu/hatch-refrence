use super::*;
use serde_json::json;

#[test]
fn usage_from_both_wire_shapes() {
    let responses = json!({"usage": {"input_tokens": 50, "output_tokens": 20,
        "input_tokens_details": {"cached_tokens": 32},
        "output_tokens_details": {"reasoning_tokens": 12}}});
    assert_eq!(
        usage_from_json(&responses),
        Some(Usage {
            prompt_tokens: 50,
            completion_tokens: 20,
            cached_tokens: 32,
            reasoning_tokens: 12
        })
    );
    let completed = json!({"type": "response.completed",
        "response": {"usage": {"input_tokens": 7, "output_tokens": 3}}});
    assert_eq!(
        usage_from_json(&completed).map(|u| (u.prompt_tokens, u.completion_tokens)),
        Some((7, 3))
    );
    let chat = json!({"usage": {"prompt_tokens": 9, "completion_tokens": 4,
        "prompt_tokens_details": {"cached_tokens": 5}}});
    assert_eq!(
        usage_from_json(&chat).map(|u| (u.prompt_tokens, u.completion_tokens, u.cached_tokens)),
        Some((9, 4, 5))
    );
    assert_eq!(usage_from_json(&json!({"output": []})), None);
    assert_eq!(
        model_from_body(b"{\"model\": \"gpt-6-luna\"}"),
        "gpt-6-luna"
    );
    assert_eq!(model_from_body(b"not json"), "-");
}

#[test]
fn sse_scanner_survives_chunk_boundaries() {
    let mut s = SseUsageScanner::new();
    // Event split mid-JSON across three chunks.
    assert_eq!(
        s.push(b"event: response.output_text.delta\ndata: {\"type\": \"response."),
        None
    );
    assert_eq!(s.push(b"output_text.delta\"}\n\ndata: {\"type\": \"response.completed\", \"response\": {\"usage\": {\"input_tokens\": 11"), None);
    let found = s.push(b", \"output_tokens\": 2}}}\n\n");
    assert_eq!(
        found.map(|u| (u.prompt_tokens, u.completion_tokens)),
        Some((11, 2))
    );
    // Later usage in the same stream does not overwrite the first.
    assert_eq!(
        s.push(b"data: {\"usage\": {\"input_tokens\": 99, \"output_tokens\": 99}}\n\n"),
        found
    );
    // [DONE] is ignored.
    let mut s2 = SseUsageScanner::new();
    assert_eq!(s2.push(b"data: [DONE]\n\n"), None);
}
