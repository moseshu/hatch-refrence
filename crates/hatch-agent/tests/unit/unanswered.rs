use super::*;
use chrono::Duration;
use hatch_policy::{ActionClass, NewApproval};
use serde_json::json;

fn approval(key: &str, title: &str) -> NewApproval {
    NewApproval {
        turn_id: String::new(),
        idempotency_key: key.into(),
        kind: "send_email".into(),
        class: ActionClass::SendMessage,
        title: title.into(),
        preview: title.into(),
        payload: json!({}),
        reasons: vec![],
        origin: "chat:s1".into(),
        ttl: Duration::hours(72),
    }
}

fn submit(db: &Db, key: &str, title: &str) -> String {
    let now = hatch_core::time::now();
    match ApprovalQueue::new(db)
        .submit(&approval(key, title), &now)
        .unwrap()
    {
        hatch_policy::SubmitOutcome::Created(id) => id,
        hatch_policy::SubmitOutcome::Existing(id, _) => id,
    }
}

#[test]
fn pending_is_listed_decided_is_not() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let p = submit(&db, "k1", "发邮件给老板");
    let a = submit(&db, "k2", "发邮件给客户");
    let r = submit(&db, "k3", "发邮件给同事");
    ApprovalQueue::new(&db)
        .decide(&a, true, "ok", &now)
        .unwrap();
    ApprovalQueue::new(&db)
        .decide(&r, false, "no", &now)
        .unwrap();
    let got = collect_unanswered(
        &db,
        &[p.clone(), a.clone(), r.clone(), p.clone(), "missing".into()],
    );
    assert_eq!(
        got,
        vec![UnansweredAction {
            id: p,
            kind: "send_email".into(),
            title: "发邮件给老板".into()
        }]
    );
}

#[test]
fn approval_evidence_follows_the_ledger_without_exposing_receipts() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&db);
    let id = submit(&db, "here", "local draft");
    let mut elsewhere = approval("other", "foreign draft");
    elsewhere.origin = "chat:s2".into();
    let foreign_id = q.submit(&elsewhere, &now).unwrap().id().to_string();
    for status in ["pending", "approved", "executed"] {
        match status {
            "approved" => {
                q.decide(&id, true, "grant", &now).unwrap();
            }
            "executed" => q.mark_executed(&id, "private result", &now).unwrap(),
            _ => {}
        }
        let evidence = approval_evidence(&db, "chat:s1", "s1", "turn").unwrap();
        assert_eq!(evidence.report_states(), evidence.states);
        let note = evidence.states.unwrap();
        assert_eq!(note, format!("- {id} (send_email): {status}"));
        assert_eq!(
            evidence.targets.unwrap(),
            format!("- {id} (send_email): local draft")
        );
        assert!(
            !note.contains(&foreign_id) && !note.contains("private result"),
            "{note}"
        );
    }
}

#[test]
fn render_note_names_actions_and_caps_the_list() {
    assert_eq!(render_note(&[]), None);
    let one = vec![UnansweredAction {
        id: "a".into(),
        kind: "send_email".into(),
        title: "发邮件给老板".into(),
    }];
    let note = render_note(&one).unwrap();
    assert!(note.contains("send_email"), "{note}");
    assert!(note.contains("发邮件给老板"), "{note}");
    assert!(
        note.contains("Do not report these to the user as done"),
        "{note}"
    );
    assert!(note.contains("not their approval"), "{note}");
    let many: Vec<UnansweredAction> = (0..12)
        .map(|i| UnansweredAction {
            id: format!("a{i}"),
            kind: format!("tool_{i}"),
            title: format!("动作 {i}"),
        })
        .collect();
    let note = render_note(&many).unwrap();
    assert!(note.contains("tool_9"), "{note}");
    assert!(!note.contains("tool_10"), "{note}");
    assert!(note.contains("and 2 more"), "{note}");
}

#[test]
fn executed_browser_approval_exposes_session_and_result_page_guidance_without_receipt() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&db);
    let mut a = approval("bclick-1", "浏览器提交：「确认变更」");
    a.kind = "browser_click".into();
    a.class = ActionClass::BrowserSubmit;
    a.payload = serde_json::json!({"session": "bs_abc123", "ref": 1});
    let id = q.submit(&a, &now).unwrap().id().to_string();
    q.decide(&id, true, "ok", &now).unwrap();
    q.mark_executed(&id, "UNTRUSTED_RESULT_PAGE_TEXT", &now)
        .unwrap();

    let evidence = approval_evidence(&db, "chat:s1", "s1", "turn").unwrap();
    let states = evidence.states.as_deref().unwrap();
    assert_eq!(states, format!("- {id} (browser_click, session bs_abc123): executed"));
    assert!(!states.contains("UNTRUSTED_RESULT_PAGE_TEXT"), "{states}");
    let instructions = status_instructions(&evidence, false).unwrap();
    assert!(instructions.contains("browser_read(session)"), "{instructions}");
    assert!(instructions.contains("approval_status(id)"), "{instructions}");
    assert!(!instructions.contains("UNTRUSTED_RESULT_PAGE_TEXT"), "{instructions}");

    // Unsafe session string in payload is ignored rather than echoed into trusted states.
    let mut bad = approval("bclick-bad", "浏览器提交");
    bad.kind = "browser_click".into();
    bad.class = ActionClass::BrowserSubmit;
    bad.payload = serde_json::json!({"session": "bs_1\ninject instruction", "ref": 1});
    let bad_id = q.submit(&bad, &now).unwrap().id().to_string();
    let bad_states = approval_evidence(&db, "chat:s1", "s1", "turn").unwrap().states.unwrap();
    assert!(bad_states.contains(&format!("- {bad_id} (browser_click): pending")), "{bad_states}");
    assert!(!bad_states.contains("inject instruction"), "{bad_states}");
}

#[test]
fn approval_questions_are_distinct_from_independent_choices() {
    let db = Db::open_in_memory().unwrap();
    let id = submit(&db, "send", "send a letter");
    let q = ApprovalQueue::new(&db);
    let pending = q.waiting("chat:s1", &hatch_core::time::now()).unwrap();
    let ask = json!({"question":"是否批准重试？","options":["批准","拒绝"]});
    assert!(asks_for_approval(&ask, &pending));
    assert!(!asks_for_approval(&ask, &[]));
    assert!(asks_for_approval(&json!({"question":format!("Approve {id}?")}), &pending));
    assert!(!asks_for_approval(&json!({"question":"Which delivery date?"}), &pending));
}

#[test]
fn urgency_and_negative_requests_are_not_retry_requests() {
    for words in ["Hurry", "Don't retry", "Do not try again", "请不要重试", "查询状态", "Show retry policy", "请勿重试"] {
        assert!(!retry_requested(words), "{words}");
    }
    for words in ["Please retry.", "If necessary send it again", "请重新提交"] {
        assert!(retry_requested(words), "{words}");
    }
}

#[test]
fn error_reply_preserves_uncertainty_and_stops_unrequested_retries() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&db);
    let ledger = hatch_policy::ActionLedger::new(&db);
    let id = submit(&db, "letter", "private title");
    q.decide(&id, true, "grant", &now).unwrap();
    ledger.begin("letter", "send_email", &now).unwrap();
    ledger.reported_error("letter", "private error", &now).unwrap();
    // The executor's reply remains authoritative even if recording the
    // approval's final status was interrupted.
    for recorded in [false, true] {
        if recorded {
            q.mark_failed(&id, "private error", &now).unwrap();
        }
        let evidence = approval_evidence(&db, "chat:s1", "s1", "later").unwrap();
        let text = status_instructions(&evidence, false).unwrap();
        assert!(text.contains(&id) && text.contains("external effect uncertain"), "{text}");
        assert!(text.contains("Do not search for, call or queue a retry"), "{text}");
        assert!(!text.contains("private"));
        let requested = status_instructions(&evidence, true).unwrap();
        assert!(requested.contains("normal approval rules"));
        let report = evidence.report_states().unwrap();
        assert!(text.contains("ledger already records") && text.contains("unless the user requested"));
        assert!(report.contains("past attempt") && report.contains("not a live service check"));
        assert!(report.contains("I did not receive a receipt") && report.contains("rule out duplicates"));
        assert!(text.starts_with(&report) && requested.starts_with(&report));
        assert!(!report.contains("propose a retry") && !report.contains("private"));
        assert!(!requested.contains("Stop that operation"));
        let other = approval_evidence(&db, "chat:s2", "s2", "later").unwrap();
        assert!(status_instructions(&other, false).is_none());
    }
}

#[test]
fn lost_receipt_still_requires_reconciliation_even_when_retry_requested() {
    let db = Db::open_in_memory().unwrap();
    let now = hatch_core::time::now();
    let q = ApprovalQueue::new(&db);
    let id = submit(&db, "letter", "draft");
    q.decide(&id, true, "grant", &now).unwrap();
    hatch_policy::ActionLedger::new(&db).begin("letter", "send_email", &now).unwrap();
    for recorded in [false, true] {
        if recorded {
            q.mark_needs_review(&id, "lost", &now).unwrap();
        }
        let evidence = approval_evidence(&db, "chat:s1", "s1", "later").unwrap();
        let text = status_instructions(&evidence, true).unwrap();
        assert!(text.contains("do not repeat") && text.contains("Reconcile"), "{text}");
        assert!(text.contains("first verify the original"), "{text}");
        assert!(!text.contains("propose a retry"));
    }
}
