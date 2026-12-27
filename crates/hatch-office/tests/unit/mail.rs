use super::*;
use hatch_connectors::ParsedMail;
use hatch_store::Db;

fn ctx(db: &Db) -> ToolContext<'_> {
    ToolContext {
        turn_id: String::new(),
        db,
        now: hatch_core::time::now(),
        tz: chrono_tz::Asia::Shanghai,
        user_email: "moses@126.example".into(),
        user_name: "Moses".into(),
        origin: "chat:t".into(),
        tainted: false,
        call_id: "c".into(),
        cancel: hatch_core::CancelToken::new(),
        intent_review: None,
    }
}

#[test]
fn search_results_carry_no_real_address_or_name() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    MailRepo::new(&db)
        .store(
            "moses@126.example",
            &ParsedMail {
                uid: Some(1),
                message_id: "<m1@corp.example>".into(),
                from_addr: "li.ting@corp.example".into(),
                from_name: "李婷".into(),
                to: vec!["moses@126.example".into()],
                subject: "明天评审会：方案 B 通过".into(),
                sent_at: None,
                body: "Moses：\n明天 10 点评审会，方案 B 通过了。\n李婷".into(),
            },
            &now,
        )
        .unwrap();
    let out = MailSearch
        .call(&json!({"query": "方案 B"}), &ctx(&db))
        .unwrap();
    let text = &out.content;
    assert!(
        !text.contains("li.ting@corp.example"),
        "sender address leaked"
    );
    assert!(!text.contains("moses@126.example"), "owner address leaked");
    assert!(!text.contains("李婷"), "sender name leaked");
    assert!(!text.contains("Moses"), "owner name leaked");
    assert!(
        text.contains("发件人A <sender-a@example.invalid>"),
        "code missing: {text}"
    );
    assert!(text.contains("方案 B 通过"), "decision text must survive");
    assert!(text.contains("我："), "owner name maps to 我 in the body");
    assert!(text.contains("1 mails total"), "count header missing: {text}");
}

#[test]
fn empty_search_carries_guidance() {
    let db = Db::open_in_memory().unwrap();
    let out = MailSearch.call(&json!({"query": "不存在的词"}), &ctx(&db)).unwrap();
    assert!(out.content.contains("Suggestion"), "{}", out.content);
}

#[test]
fn keywords_can_span_fields_and_sender_filter_also_bounds_partial_matches() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    for (uid, from, subject, body) in [
        (1, "desk@relay.example", "海湾登记", "设备编号已确认。"),
        (2, "desk@relay.example", "海湾正式答复", "设备改期至明天。"),
        (3, "notes@relay.example", "海湾转述", "设备改期至下午。"),
    ] {
        MailRepo::new(&db)
            .store(
                "moses@126.example",
                &ParsedMail {
                    uid: Some(uid),
                    message_id: format!("<{uid}@relay.example>"),
                    from_addr: from.into(),
                    from_name: String::new(),
                    to: vec![],
                    subject: subject.into(),
                    sent_at: Some(now),
                    body: body.into(),
                },
                &now,
            )
            .unwrap();
    }
    let full = MailSearch
        .call(
            &json!({"query": "海湾、正式答复 设备改期", "from": "Desk@relay.example"}),
            &ctx(&db),
        )
        .unwrap()
        .content;
    assert!(full.contains("海湾正式答复"), "{full}");
    assert!(
        !full.contains("海湾登记") && !full.contains("海湾转述"),
        "{full}"
    );
    assert!(
        !full.contains("Partial keyword matches") && !full.contains("desk@relay.example"),
        "{full}"
    );

    let partial = MailSearch
        .call(
            &json!({"query": "海湾 尚未同步", "from": "desk@relay.example"}),
            &ctx(&db),
        )
        .unwrap()
        .content;
    assert!(partial.contains("Partial keyword matches"), "{partial}");
    assert!(
        partial.contains("海湾登记") && partial.contains("海湾正式答复"),
        "{partial}"
    );
    assert!(!partial.contains("海湾转述"), "{partial}");
}

#[test]
fn long_body_keeps_head_and_tail() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let body = format!("开头结论。{}结尾落款。", "填充。".repeat(400));
    MailRepo::new(&db)
        .store(
            "moses@126.example",
            &ParsedMail {
                uid: Some(2),
                message_id: "<m2@corp.example>".into(),
                from_addr: "li.ting@corp.example".into(),
                from_name: "李婷".into(),
                to: vec!["moses@126.example".into()],
                subject: "长邮件".into(),
                sent_at: None,
                body,
            },
            &now,
        )
        .unwrap();
    let out = MailSearch.call(&json!({"query": "长邮件"}), &ctx(&db)).unwrap();
    assert!(out.content.contains("开头结论"), "{}", out.content);
    assert!(out.content.contains("结尾落款"), "tail lost: {}", out.content);
    assert!(out.content.contains("中间省略"), "{}", out.content);
}
