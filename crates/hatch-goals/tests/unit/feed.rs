use super::*;
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::types::ChatResponse;
use std::sync::Arc;

fn fact(id: &str) -> Fact {
    Fact { id: id.into(), kind: "mail".into(), label: "邮件".into(), text: "一封邮件".into(), source: "mail:x".into() }
}

#[test]
fn feed_items_always_cite_known_facts() {
    let facts = vec![fact("F1"), fact("F2")];
    let v = serde_json::json!({"items": [
        {"text": "有依据", "refs": ["F1"]},
        {"text": "引用了不存在的事实", "refs": ["F9"]},
        {"text": "没有引用", "refs": []},
        {"text": "", "refs": ["F2"]},
        {"text": "两个依据都对", "refs": ["F1", "F2"]}
    ]});
    let (items, dropped) = validate(&v, &facts);
    assert_eq!(items.len(), 2);
    assert_eq!(dropped, 3);
    assert_eq!(items[0].refs, vec!["F1"]);
    assert_eq!(items[1].refs, vec!["F1", "F2"]);
}

#[test]
fn intro_item_text_is_fixed_and_claims_nothing_personal() {
    assert!(INTRO_TEXT.contains("标明了来源"));
    assert!(!INTRO_TEXT.contains("我记得") && !INTRO_TEXT.contains("你喜欢"));
    let db = Db::open_in_memory().unwrap();
    let store = FeedStore::new(&db);
    let now = hatch_core::time::now();
    assert!(store.ensure_intro(&now).unwrap());
    assert!(!store.ensure_intro(&now).unwrap(), "intro is inserted exactly once");
    let items = store.list(10).unwrap();
    assert_eq!(items.len(), 1);
    assert!(items[0].is_intro);
    assert_eq!(items[0].content, INTRO_TEXT);
    assert!(items[0].source_facts.is_empty(), "intro is the only item allowed without source facts");
}

#[test]
fn fallback_items_cite_their_own_fact() {
    let g = Gathered { facts: vec![fact("F1")], gaps: vec![] };
    let items = fallback_items(&g);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].refs, vec!["F1"]);
}

#[test]
fn compose_validates_model_output_and_falls_back() {
    let g = Gathered { facts: vec![fact("F1")], gaps: vec![] };
    let model = Arc::new(ScriptedModel::ok("m", vec![ChatResponse::text(
        r#"{"items": [{"text": "模型写的", "refs": ["F1"]}, {"text": "编的", "refs": ["F7"]}]}"#,
    )]));
    let router = Router::single(model);
    let (items, _, fallback) = compose(Some(&router), "prompt", &g, &CancelToken::new()).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].content, "模型写的");
    assert!(fallback.unwrap().contains("丢弃无依据条目 1"));
    let (items, _, _) = compose(None, "prompt", &g, &CancelToken::new()).unwrap();
    assert_eq!(items.len(), 1, "no model: plain fact list");
}
