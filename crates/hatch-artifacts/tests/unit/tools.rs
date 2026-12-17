use super::*;
use hatch_tools::tool::ToolContext;
use hatch_core::CancelToken;
use hatch_store::Db;

fn ctx(db: &Db) -> ToolContext<'_> {
    ToolContext {
        turn_id: String::new(),
        db,
        now: hatch_core::time::now(),
        tz: chrono_tz::Asia::Shanghai,
        user_email: "me@126.com".into(),
        user_name: String::new(),
        origin: "chat:s1".into(),
        tainted: false,
        call_id: "c1".into(),
        cancel: CancelToken::new(),
        intent_review: None,
    }
}

#[test]
fn show_options_returns_widget_payload_and_full_text() {
    let db = Db::open_in_memory().unwrap();
    let tool = ShowOptions;
    let out = tool
        .call(&json!({"title": "选一个", "options": [{"id": "a", "label": "方案 A", "reply": "选 A"}]}), &ctx(&db))
        .unwrap();
    assert!(out.content.contains("方案 A") && out.content.contains("选 A"));
    let w = out.widget.expect("widget payload rides with the result");
    assert_eq!(w["type"], "options");
    assert!(w["embed_token"].as_str().is_some_and(|t| !t.is_empty()));
    // The tool result text is the fallback: a client without a UI
    // shows exactly this and loses nothing.
    assert_eq!(out.content, text_fallback(&Widget::from_json(&w).unwrap()));
}

#[test]
fn deliver_artifact_needs_share_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("artifacts");
    let db = Db::open_in_memory().unwrap();
    let store = ArtifactStore::new(&root);
    let built = store.build(None, "周报", ArtifactKind::Document, "内容", "cli").unwrap();
    let tool = DeliverArtifact { root: root.clone() };
    // Unshared: refused before any approval is queued.
    assert!(tool.to_approval(&json!({"id": built.meta.id}), &ctx(&db)).is_err());
    store.mark_shared(&built.meta.id, "appr_1").unwrap();
    let approval = tool.to_approval(&json!({"id": built.meta.id}), &ctx(&db)).unwrap().expect("approval");
    assert_eq!(approval.kind, "deliver_artifact");
    assert_eq!(approval.class, ActionClass::SendMessage);
    assert!(tool.call(&json!({}), &ctx(&db)).is_err(), "direct call is refused");
    // Unknown id fails at plan time.
    assert!(tool.to_approval(&json!({"id": "art_nope"}), &ctx(&db)).is_err());
}

#[test]
fn create_artifact_defers_to_approval_and_share_needs_existing_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("artifacts");
    let db = Db::open_in_memory().unwrap();
    let tool = CreateArtifact { workspace: None };
    let approval = tool
        .to_approval(&json!({"title": "周报", "kind": "document", "content": "# 周报\n"}), &ctx(&db))
        .unwrap()
        .expect("approval");
    assert_eq!(approval.kind, "create_artifact");
    assert_eq!(approval.class, ActionClass::WriteFile);
    assert!(tool.call(&json!({}), &ctx(&db)).is_err(), "direct call is refused");
    // Unknown kind is rejected before any approval is queued.
    assert!(tool
        .to_approval(&json!({"title": "x", "kind": "pdf", "content": "x"}), &ctx(&db))
        .is_err());
    // Sharing a nonexistent artifact fails at plan time.
    let share = ShareArtifact { root };
    assert!(share.to_approval(&json!({"id": "art_nope"}), &ctx(&db)).is_err());
}
