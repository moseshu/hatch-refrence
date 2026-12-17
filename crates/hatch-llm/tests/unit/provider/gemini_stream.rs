use super::*;
use crate::provider::sse::SseParser;
use crate::stream::Collected;

#[test]
fn chunks_fold_into_the_buffered_response() {
    let chunks = [
        json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "你"}]}}], "modelVersion": "g"}),
        json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "好"},
            {"functionCall": {"name": "calendar_list", "args": {"days": 1}}, "thoughtSignature": "S"}]}}]}),
        json!({"candidates": [{"finishReason": "STOP", "content": {"role": "model", "parts": []}}],
               "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 4, "thoughtsTokenCount": 2}}),
    ];
    let sse: String = chunks.iter().map(|c| format!("data: {c}\r\n\r\n")).collect();
    let mut c = Collected::default();
    let mut st = GeminiStreamState::default();
    let mut sink = c.sink();
    for ev in SseParser::new().push(sse.as_bytes()) {
        st.on_chunk(&serde_json::from_str(&ev.data).unwrap(), &mut sink).unwrap();
    }
    let r = st.finish(&mut sink).unwrap();
    drop(sink);
    let buffered = Gemini::parse_response(&json!({"modelVersion": "g", "candidates": [{"finishReason": "STOP",
        "content": {"parts": [{"text": "你好"}, {"functionCall": {"name": "calendar_list", "args": {"days": 1}}, "thoughtSignature": "S"}]}}],
        "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 4, "thoughtsTokenCount": 2}}))
    .unwrap();
    assert_eq!(r, buffered);
    assert_eq!(c.text(), "你好");
    assert_eq!(r.tool_calls[0].id, "gemini_call_0~sig~S");
}
