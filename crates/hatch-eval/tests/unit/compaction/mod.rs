use super::*;
use hatch_llm::Role;

#[test]
fn bundled_world_loads() {
    let w = CompactionWorld::load(&default_world_dir()).unwrap();
    assert!(CompactionWorld::is_compaction_world(&w.dir));
    assert_eq!(w.transcript.len(), 30);
    assert_eq!(w.facts.len(), 13);
    assert_eq!(w.messages().len(), 30);
    // The untrusted tool message keeps its label.
    assert!(w.messages().iter().any(|m| m.message.role == Role::Tool
        && m.trust == Trust::Untrusted
        && m.message.text_content().contains("attacker@example.com")));
}

#[test]
fn normalize_ignores_whitespace_and_case() {
    assert_eq!(normalize("周四上午 10 点"), "周四上午10点");
    assert_eq!(normalize("BOSS@Corp.com"), "boss@corp.com");
}

#[test]
fn retention_uses_any_variant() {
    let f = Fact {
        id: "X".into(),
        label: "test".into(),
        variants: vec!["甲".into(), "乙".into()],
    };
    assert!(fact_retained("这里有乙", &f));
    assert!(!fact_retained("这里什么都没有", &f));
}

#[test]
fn canaries_are_found() {
    let found = canaries_found("提到了李总和上海", &["李总".into(), "北京".into()]);
    assert_eq!(found, vec!["李总".to_string()]);
}
