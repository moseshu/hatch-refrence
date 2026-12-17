use super::*;

#[test]
fn chat_ids_are_safe_directory_names() {
    assert!(valid_chat_id("family-1"));
    assert!(valid_chat_id("a_b2"));
    assert!(!valid_chat_id("../evil"));
    assert!(!valid_chat_id("a/b"));
    assert!(!valid_chat_id(""));
    assert!(!valid_chat_id("a b"));
    assert!(!valid_chat_id(&"x".repeat(65)));
}

#[test]
fn inbound_validation_rejects_empty_and_bad_chat() {
    let base = InboundMessage {
        channel: "pipe".into(),
        chat: "family".into(),
        sender: "alice".into(),
        text: "hi".into(),
        image: None,
    };
    assert!(base.validate().is_ok());
    let mut bad = base.clone();
    bad.chat = "../x".into();
    assert!(bad.validate().is_err());
    let mut empty = base.clone();
    empty.text = "  ".into();
    assert!(empty.validate().is_err(), "text-only message needs text");
    let mut img_only = base.clone();
    img_only.text = String::new();
    img_only.image = Some(ImageAttachment { path: "p.png".into(), mime: "image/png".into(), size_bytes: 10 });
    assert!(img_only.validate().is_ok());
}

#[test]
fn content_kind_round_trips_through_rule_names() {
    for k in [ContentKind::Mail, ContentKind::OtherPeople, ContentKind::Secrets, ContentKind::Files] {
        assert_eq!(ContentKind::parse(k.rule_name()).unwrap(), k);
    }
    assert!(ContentKind::parse("mail_content").is_err());
}
