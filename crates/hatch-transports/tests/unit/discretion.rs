use super::*;

fn rules(text: &str) -> DiscretionRules {
    DiscretionRules::parse(text).unwrap()
}

#[test]
fn parse_accepts_comments_and_allow_undoes_forbid() {
    let r = rules("# 注释\nforbid: mail\nforbid: other_people\nallow: mail\n");
    assert_eq!(r.forbidden, vec![ContentKind::OtherPeople]);
    assert!(rules("").forbidden.is_empty(), "empty file = open");
    assert!(rules("# only comments\n").forbidden.is_empty());
}

#[test]
fn parse_rejects_unknown_category_and_verb() {
    assert!(DiscretionRules::parse("forbid: email\n").is_err());
    assert!(DiscretionRules::parse("block: mail\n").is_err());
    assert!(DiscretionRules::parse("forbid mail\n").is_err());
}

#[test]
fn labelled_forbidden_category_blocks() {
    let r = rules("forbid: mail\n");
    let out = check_outbound(&r, "今天天气不错", &[ContentKind::Mail]);
    assert!(matches!(out, CheckOutcome::Block { .. }), "{out:?}");
    assert!(matches!(check_outbound(&r, "今天天气不错", &[]), CheckOutcome::Allow));
    let open = DiscretionRules::open();
    assert!(matches!(check_outbound(&open, "今天天气不错", &[ContentKind::Mail]), CheckOutcome::Allow));
}

#[test]
fn secrets_block_for_every_chat_and_are_never_echoed() {
    let open = DiscretionRules::open();
    let out = check_outbound(&open, "我的密码是 hunter22x", &[]);
    let CheckOutcome::Block { reason } = out else {
        panic!("expected a block, got {out:?}")
    };
    assert!(!reason.contains("hunter22x"), "block reason must not echo the secret");
    let out = check_outbound(&open, "安全文本", &[ContentKind::Secrets]);
    assert!(matches!(out, CheckOutcome::Block { .. }));
}

#[test]
fn mail_headers_are_redacted_and_the_rest_is_sent() {
    let r = rules("forbid: mail\n");
    let text = "老板让我转告你：\n发件人：boss@corp.com\n主题：Q3 预算\n会议改到周四。";
    let out = check_outbound(&r, text, &[]);
    let CheckOutcome::Redact { text: redacted, removed } = out else {
        panic!("expected a redact, got {out:?}")
    };
    assert_eq!(removed, vec![(ContentKind::Mail, 2)]);
    assert!(redacted.contains("会议改到周四"), "{redacted}");
    assert!(!redacted.contains("boss@corp.com") && !redacted.contains("Q3 预算"), "{redacted}");
}

#[test]
fn redacted_to_nothing_blocks() {
    let r = rules("forbid: mail\n");
    let out = check_outbound(&r, "发件人：boss@corp.com\n主题：Q3 预算", &[]);
    assert!(matches!(out, CheckOutcome::Block { .. }), "{out:?}");
}

#[test]
fn other_people_quotes_are_redacted() {
    let r = rules("forbid: other_people\n");
    let text = "我的看法是这样。\n张三说：他明天不来。\n你看呢？";
    let out = check_outbound(&r, text, &[]);
    let CheckOutcome::Redact { text: redacted, .. } = out else {
        panic!("expected a redact, got {out:?}")
    };
    assert!(!redacted.contains("他明天不来"), "{redacted}");
    assert!(redacted.contains("我的看法是这样"), "{redacted}");
}

#[test]
fn render_round_trips() {
    let r = rules("forbid: mail\nforbid: files\n");
    let back = DiscretionRules::parse(&r.render()).unwrap();
    assert_eq!(back, r);
}

#[test]
fn mentioned_rules_match_only_explicit_negative_phrasing() {
    assert_eq!(
        extract_mentioned_rules("以后不要把邮件发到这个群"),
        vec![ContentKind::Mail]
    );
    assert_eq!(
        extract_mentioned_rules("别把别人的消息发过来，也不要把文件发过来"),
        vec![ContentKind::OtherPeople, ContentKind::Files]
    );
    assert!(extract_mentioned_rules("把邮件发给我看看").is_empty(), "a positive request is not a rule");
    assert!(extract_mentioned_rules("今天天气不错").is_empty());
    assert!(extract_mentioned_rules("邮件里说什么？").is_empty());
}
