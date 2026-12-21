use super::*;
use crate::types::ChatMessage;
use std::time::Instant;

/// A model that takes its time, like a real endpoint.
struct Slow;
impl ChatModel for Slow {
    fn name(&self) -> String {
        "slow".into()
    }
    fn chat(&self, _req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        std::thread::sleep(Duration::from_secs(3));
        Ok(ChatResponse::text("late"))
    }
}

#[test]
fn cancel_returns_promptly_while_the_call_is_in_flight() {
    let model: Arc<dyn ChatModel> = Arc::new(Slow);
    let token = CancelToken::new();
    let t2 = token.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        t2.cancel("Ctrl-C");
    });
    let started = Instant::now();
    let e = call(&model, &ChatRequest::new(vec![ChatMessage::user("hi")]), &token, None, &Workers::default()).unwrap_err();
    assert!(e.is_cancelled(), "{e}");
    assert!(e.message.contains("Ctrl-C"));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn uncancelled_calls_return_the_answer_and_stream_events() {
    let model: Arc<dyn ChatModel> = Arc::new(crate::scripted::ScriptedModel::ok("m", vec![ChatResponse::text("ok")]));
    let mut got = Vec::new();
    let mut sink = |e: StreamEvent| got.push(e);
    let r = call(&model, &ChatRequest::new(vec![]), &CancelToken::new(), Some(&mut sink), &Workers::default()).unwrap();
    assert_eq!(r.content.as_deref(), Some("ok"));
    assert!(got.contains(&StreamEvent::TextDelta("ok".into())));
}
