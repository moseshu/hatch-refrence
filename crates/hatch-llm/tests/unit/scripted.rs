use super::*;
use crate::types::ChatMessage;

#[test]
fn scripted_replays_then_errors() {
    let m = ScriptedModel::ok("t", vec![ChatResponse::text("a")]);
    let req = ChatRequest::new(vec![ChatMessage::user("x")]);
    assert_eq!(m.chat(&req).unwrap().content.as_deref(), Some("a"));
    assert!(m.chat(&req).is_err());
    assert_eq!(m.requests().len(), 2);
}

#[test]
fn fn_model_calls_closure() {
    let m = FnModel::new("echo", |r| Ok(ChatResponse::text(r.messages[0].text_content())));
    let req = ChatRequest::new(vec![ChatMessage::user("你好")]);
    assert_eq!(m.chat(&req).unwrap().content.as_deref(), Some("你好"));
}
