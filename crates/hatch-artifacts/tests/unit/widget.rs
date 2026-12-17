use super::*;
use serde_json::json;

fn options_widget() -> Widget {
    Widget::from_json(&json!({
        "type": "options", "title": "选一个",
        "options": [
            {"id": "a", "label": "方案 A", "reply": "选 A"},
            {"id": "b", "label": "方案 B", "reply": "选 B"}
        ]
    }))
    .unwrap()
}

#[test]
fn schema_rejects_bad_type_and_missing_fields() {
    assert!(Widget::from_json(&json!({"type": "nope", "title": "t"})).is_err());
    assert!(Widget::from_json(&json!({"type": "options", "title": "t"})).is_err());
    assert!(Widget::from_json(&json!({"type": "options", "title": "t", "options": []})).is_err());
    assert!(Widget::from_json(&json!({"type": "options", "title": "t", "options": [{"id": "a", "label": "A"}]})).is_err());
    assert!(Widget::from_json(&json!({"type": "list", "title": "t", "rows": []})).is_err());
    assert!(Widget::from_json(&json!({"type": "html", "title": "t"})).is_err());
    assert!(Widget::from_json(&json!({"title": "t"})).is_err());
    assert!(Widget::from_json(&json!({"type": "options"})).is_err());
    assert!(Widget::from_json(&json!("not an object")).is_err());
}

#[test]
fn embed_token_inert_without_token_active_with_token() {
    let w = options_widget();
    let inert = render(&w, false);
    assert!(inert.card.is_none(), "no card without the token");
    assert!(inert.text.contains("方案 A") && inert.text.contains("方案 B"));
    let active = render(&w, true);
    let card = active.card.expect("card with the token");
    assert_eq!(card["type"], "options");
    assert_eq!(card["embed_token"], w.embed_token);
    assert_eq!(active.text, inert.text, "text fallback is identical either way");
}

#[test]
fn text_fallback_contains_every_option_and_link() {
    let w = Widget::from_json(&json!({
        "type": "list", "title": "文档",
        "rows": [
            {"title": "周报", "subtitle": "第 3 周", "link": "artifacts/art1/v1/content.md"},
            {"title": "笔记", "subtitle": "", "link": "#top"}
        ]
    }))
    .unwrap();
    let text = text_fallback(&w);
    assert!(text.contains("周报") && text.contains("第 3 周"));
    assert!(text.contains("artifacts/art1/v1/content.md"));
    assert!(text.contains("笔记") && text.contains("#top"));
    let o = options_widget();
    let t = text_fallback(&o);
    assert!(t.contains("方案 A") && t.contains("选 A") && t.contains("方案 B") && t.contains("选 B"));
}


#[test]
fn html_widget_is_sanitised_on_parse() {
    let w = Widget::from_json(&json!({"type": "html", "title": "卡片", "html": "<p>好</p><script>坏</script>"})).unwrap();
    let html = w.to_json()["html"].as_str().expect("html field").to_string();
    assert!(html.contains("好") && !html.contains("script"));
    assert!(strip_tags_to_text(&html).contains("好"));
}
