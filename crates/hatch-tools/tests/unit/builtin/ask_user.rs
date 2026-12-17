use super::*;
use hatch_store::Db;

fn ctx<'a>(db: &'a Db) -> ToolContext<'a> {
    ctx_for_turn(db, "turn-1")
}

fn ctx_for_turn<'a>(db: &'a Db, turn_id: &str) -> ToolContext<'a> {
    ToolContext {
        turn_id: turn_id.into(),
        db,
        now: now_ts(),
        tz: "Asia/Shanghai".parse().unwrap(),
        user_email: "me@example.com".into(),
        user_name: "Tester".into(),
        origin: "test".into(),
        tainted: false,
        call_id: "c1".into(),
        cancel: hatch_core::CancelToken::new(),
        intent_review: None,
    }
}

fn submit_question(db: &Db) -> String {
    let ctx = ctx(db);
    let q = ApprovalQueue::new(db);
    // The payload the key is derived from: build it once so the
    // key and the stored payload can never drift apart.
    let payload = AskUserPayload {
        question: "选哪个".into(),
        options: vec![
            // Plain labels, no descriptions: exactly the payload
            // AskUser::call derives from the ["甲", "乙"] args
            // the tests below pass it, so the key matches.
            AskOption {
                label: "甲".into(),
                description: String::new(),
            },
            AskOption {
                label: "乙".into(),
                description: String::new(),
            },
        ],
        allow_other: true,
    };
    match q
        .submit(
            &NewApproval {
                // Same key AskUser::call derives for ctx() above,
                // so the decided-row test reuses this question.
                // Built through the same helper, so the two can
                // never drift apart again.
                idempotency_key: question_key("test", "c1", "turn-1", &payload),
                kind: ASK_KIND.into(),
                class: ActionClass::ReadPersonal,
                title: "问题：选哪个".into(),
                preview: "问题: 选哪个".into(),
                payload: serde_json::to_value(&payload).unwrap(),
                reasons: vec![],
                origin: "test".into(),
                turn_id: "turn-1".into(),
                ttl: Duration::minutes(5),
            },
            &ctx.now,
        )
        .unwrap()
    {
        SubmitOutcome::Created(id) => id,
        SubmitOutcome::Existing(id, _) => id,
    }
}

#[test]
fn args_require_two_to_four_unique_options() {
    let db = Db::open_in_memory().unwrap();
    let ctx = ctx(&db);
    let tool = AskUser;
    assert!(tool
        .plan(&json!({"question": "q", "options": ["a"]}), &ctx)
        .is_err());
    assert!(tool
        .plan(
            &json!({"question": "q", "options": ["a", "b", "c", "d", "e"]}),
            &ctx
        )
        .is_err());
    assert!(tool
        .plan(&json!({"question": "q", "options": ["a", "a"]}), &ctx)
        .is_err());
    assert!(tool
        .plan(&json!({"question": "  ", "options": ["a", "b"]}), &ctx)
        .is_err());
    let (p, t) = parse_args(&json!({"question": "q", "options": [
        {"label": "a", "description": "d"}, "b"
    ]}))
    .unwrap();
    assert_eq!(p.options.len(), 2);
    assert_eq!(p.options[0].description, "d");
    assert_eq!(t, 300);
}

#[test]
fn answer_by_index_label_and_free_text() {
    let db = Db::open_in_memory().unwrap();
    let now = now_ts();

    let id = submit_question(&db);
    let ans = answer_question(&db, &id, Some(Choice::Index(1)), None, &now).unwrap();
    assert_eq!(ans["label"], "乙");
    // Second answer is refused.
    assert!(answer_question(&db, &id, Some(Choice::Index(0)), None, &now).is_err());

    let db = Db::open_in_memory().unwrap();
    let id = submit_question(&db);
    let ans = answer_question(&db, &id, Some(Choice::Label("甲".into())), None, &now).unwrap();
    assert_eq!(ans["choice"], 0);
    assert!(answer_question(&db, &id, Some(Choice::Label("丙".into())), None, &now).is_err());

    let db = Db::open_in_memory().unwrap();
    let id = submit_question(&db);
    let ans = answer_question(&db, &id, None, Some("都不选，我自己来".into()), &now).unwrap();
    assert_eq!(ans["text"], "都不选，我自己来");
    assert!(ans["choice"].is_null());
}

#[test]
fn answered_clarifications_bind_question_id_and_turn() {
    let db = Db::open_in_memory().unwrap();
    let before = now_ts();
    let id = submit_question(&db);
    // Unanswered: nothing to clarify with.
    assert!(answered_clarifications(&db, "test", "turn-1", &before)
        .unwrap()
        .is_empty());
    let ans = answer_question(
        &db,
        &id,
        Some(Choice::Index(1)),
        Some("越快越好".into()),
        &now_ts(),
    )
    .unwrap();
    // The waiting tool call settles an answered question to
    // Executed when it reads the answer; that is the state the
    // clarification reader looks for.
    ApprovalQueue::new(&db)
        .mark_executed(&id, &ans.to_string(), &now_ts())
        .unwrap();
    let list = answered_clarifications(&db, "test", "turn-1", &before).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].question_id, id);
    assert_eq!(list[0].question, "选哪个");
    assert_eq!(list[0].answer, "乙（越快越好）");
    // A later turn (since well after the answer) does not
    // inherit it, and neither does another origin.
    let later = before + chrono::Duration::hours(1);
    assert!(answered_clarifications(&db, "test", "turn-1", &later)
        .unwrap()
        .is_empty());
    assert!(
        answered_clarifications(&db, "chat:other", "turn-1", &before)
            .unwrap()
            .is_empty()
    );
}

/// RED (review round 2, P1): clarifications are bound to the turn
/// that asked the question. A new turn starting in the same
/// second must not inherit the previous turn's answer — the old
/// origin + whole-second `decided_at` filter leaks exactly there.
#[test]
fn answered_clarifications_are_bound_to_turn_id() {
    let db = Db::open_in_memory().unwrap();
    let before = now_ts();
    let id = submit_question(&db);
    let ans = answer_question(&db, &id, Some(Choice::Index(1)), None, &now_ts()).unwrap();
    ApprovalQueue::new(&db)
        .mark_executed(&id, &ans.to_string(), &now_ts())
        .unwrap();
    // Same second, different turn: the answer was decided after
    // `before` and under the same origin, so only the turn
    // binding can keep it out.
    let leaked = answered_clarifications(&db, "test", "turn-2", &before).unwrap();
    assert!(
        leaked.is_empty(),
        "previous turn's answer leaked into a new turn: {leaked:?}"
    );
    // The turn that asked still reads it.
    let list = answered_clarifications(&db, "test", "turn-1", &before).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].question_id, id);
    // Legacy rows recorded without a turn id never match a real
    // turn: an unbound answer is unusable, never borrowed.
    db.conn()
        .execute("UPDATE approvals SET turn_id = '' WHERE id = ?1", [&id])
        .unwrap();
    let list = answered_clarifications(&db, "test", "turn-1", &before).unwrap();
    assert!(list.is_empty(), "unbound legacy answer leaked: {list:?}");
}

#[test]
fn legacy_answer_is_ignored_when_question_options_change() {
    let db = Db::open_in_memory().unwrap();
    let old_id = submit_question(&db);
    let legacy_key = ids::stable_id("ask", &["test", "c1", "选哪个", "turn-1"]);
    db.conn()
        .execute(
            "UPDATE approvals SET idempotency_key = ?1 WHERE id = ?2",
            hatch_store::params![legacy_key, old_id],
        )
        .unwrap();
    answer_question(&db, &old_id, Some(Choice::Index(0)), None, &now_ts()).unwrap();

    let out = AskUser
        .call(
            &json!({"question": "选哪个", "options": ["丙", "丁"], "timeout_secs": 1}),
            &ctx(&db),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&out.content).unwrap()["answered"],
        false
    );
    let queue = ApprovalQueue::new(&db);
    assert_eq!(queue.list(None).unwrap().len(), 2);
    assert_eq!(queue.get(&old_id).unwrap().status, ApprovalStatus::Approved);
}

#[test]
fn timeout_returns_unanswered_and_expires_the_question() {
    let db = Db::open_in_memory().unwrap();
    let ctx = ctx(&db);
    let out = AskUser
        .call(
            &json!({"question": "选哪个", "options": ["甲", "乙"], "timeout_secs": 1}),
            &ctx,
        )
        .unwrap();
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["answered"], false);
    assert_eq!(v["reason"], "timeout");
    let rows = ApprovalQueue::new(&db).list(None).unwrap();
    assert_eq!(rows[0].status, ApprovalStatus::Expired);
}

#[test]
fn answered_question_is_settled_to_executed() {
    let db = Db::open_in_memory().unwrap();
    let id = submit_question(&db);
    answer_question(&db, &id, Some(Choice::Index(1)), None, &now_ts()).unwrap();
    // A fresh call with the same idempotency key sees the decided row.
    let ctx = ctx(&db);
    let out = AskUser
        .call(&json!({"question": "选哪个", "options": ["甲", "乙"]}), &ctx)
        .unwrap();
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["answered"], true);
    assert_eq!(v["label"], "乙");
    // The answered row is settled, not left Approved: the turn-end
    // verification counts Approved rows as pending and would
    // replace the turn's answer with a "still waiting" message.
    let row = ApprovalQueue::new(&db).get(&id).unwrap();
    assert_eq!(row.status, ApprovalStatus::Executed);
}

#[test]
fn description_distinguishes_waiting_from_show_options() {
    let d = AskUser.spec().description;
    assert!(d.contains("WAIT"), "{d}");
    assert!(d.contains("show_options"), "{d}");
    assert!(d.contains("does not wait"), "{d}");
}

#[test]
fn rejected_question_returns_declined() {
    let db = Db::open_in_memory().unwrap();
    let id = submit_question(&db);
    ApprovalQueue::new(&db)
        .decide(&id, false, "不想答", &now_ts())
        .unwrap();
    // A fresh call with the same idempotency key sees the decided row.
    let ctx = ctx(&db);
    let out = AskUser
        .call(
            &json!({"question": "选哪个", "options": ["甲", "乙"]}),
            &ctx,
        )
        .unwrap();
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["answered"], false);
    assert_eq!(v["reason"], "user_declined");
}

/// RED (review round 3, P2): the same question asked again in
/// a later turn — same origin, same model call id — must not
/// return the previous turn's answer. The idempotency key has
/// no turn in it, so submit hands back the old decided row and
/// the tool returns its answer as this turn's result.
#[test]
fn same_question_next_turn_does_not_reuse_old_answer() {
    let db = Db::open_in_memory().unwrap();
    // Turn 1 asks and gets an answer.
    let id1 = submit_question(&db);
    let ans = answer_question(&db, &id1, Some(Choice::Index(1)), None, &now_ts()).unwrap();
    ApprovalQueue::new(&db)
        .mark_executed(&id1, &ans.to_string(), &now_ts())
        .unwrap();
    // Turn 2 asks the same question with the same model call
    // id. It must wait for its own answer (here: time out),
    // not take turn 1's answer as its result.
    let ctx2 = ctx_for_turn(&db, "turn-2");
    let out = AskUser
        .call(
            &json!({"question": "选哪个", "options": ["甲", "乙"], "timeout_secs": 1}),
            &ctx2,
        )
        .unwrap();
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["answered"], false, "turn 2 must not inherit turn 1's answer: {v}");
    assert_eq!(v["reason"], "timeout");
    // Turn 2 asked its own question: two rows, turn 1's
    // answered row untouched.
    let rows = ApprovalQueue::new(&db).list(None).unwrap();
    assert_eq!(rows.len(), 2, "a new turn asks a new question: {rows:?}");
    assert_eq!(rows.iter().filter(|r| r.turn_id == "turn-1").count(), 1);
    assert_eq!(rows.iter().filter(|r| r.turn_id == "turn-2").count(), 1);
}

/// Same turn, same call, same question: resubmission is still
/// idempotent — the resumed dispatch finds the same row.
#[test]
fn same_turn_resubmission_stays_idempotent() {
    let db = Db::open_in_memory().unwrap();
    let id1 = submit_question(&db);
    let id2 = submit_question(&db);
    assert_eq!(id1, id2, "same turn re-asks the same question row");
}

/// Submit a question with plain-label options through the same
/// key helper `AskUser::call` uses, so the test cannot drift
/// from the production key.
fn submit_question_options(db: &Db, labels: &[&str]) -> String {
    let payload = AskUserPayload {
        question: "选哪个".into(),
        options: labels
            .iter()
            .map(|l| AskOption {
                label: l.to_string(),
                description: String::new(),
            })
            .collect(),
        allow_other: true,
    };
    let ctx = ctx(db);
    match ApprovalQueue::new(db)
        .submit(
            &NewApproval {
                idempotency_key: question_key("test", "c1", "turn-1", &payload),
                kind: ASK_KIND.into(),
                class: ActionClass::ReadPersonal,
                title: "问题：选哪个".into(),
                preview: payload.preview(),
                payload: serde_json::to_value(&payload).unwrap(),
                reasons: vec![],
                origin: "test".into(),
                turn_id: "turn-1".into(),
                ttl: Duration::minutes(5),
            },
            &ctx.now,
        )
        .unwrap()
    {
        SubmitOutcome::Created(id) => id,
        SubmitOutcome::Existing(id, _) => id,
    }
}

/// RED (review round 4, P2): same turn, same model call id,
/// same question text, different options — the agent kept the
/// question and changed the options. The key only covers the
/// question text, so submit hands back the old decided row and
/// the user gets the previous answer instead of the new options.
#[test]
fn same_question_text_different_options_asks_again() {
    let db = Db::open_in_memory().unwrap();
    // First ask, answered 乙.
    let id1 = submit_question_options(&db, &["甲", "乙"]);
    let ans = answer_question(&db, &id1, Some(Choice::Index(1)), None, &now_ts()).unwrap();
    assert_eq!(ans["label"], "乙");
    ApprovalQueue::new(&db)
        .mark_executed(&id1, &ans.to_string(), &now_ts())
        .unwrap();
    // Same turn, same call id, same question text — new options.
    let ctx = ctx(&db);
    let out = AskUser
        .call(
            &json!({"question": "选哪个", "options": ["甲", "丙"], "timeout_secs": 1}),
            &ctx,
        )
        .unwrap();
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(
        v["answered"], false,
        "the new options must wait for their own answer: {v}"
    );
    assert_eq!(v["reason"], "timeout");
    // A new question row, showing the new options.
    let rows = ApprovalQueue::new(&db).list(None).unwrap();
    assert_eq!(
        rows.len(),
        2,
        "changed options ask a new question: {rows:?}"
    );
    let second = rows.iter().find(|r| r.id != id1).unwrap();
    assert!(
        second.preview.contains("丙"),
        "new options shown: {}",
        second.preview
    );
    let payload: AskUserPayload = serde_json::from_value(second.payload.clone()).unwrap();
    assert_eq!(
        payload
            .options
            .iter()
            .map(|o| o.label.as_str())
            .collect::<Vec<_>>(),
        vec!["甲", "丙"]
    );
}

/// Option order is significant: reordering the options is a
/// different question, not a resubmission of the same one.
#[test]
fn option_order_swapped_is_a_different_question() {
    let db = Db::open_in_memory().unwrap();
    let id1 = submit_question_options(&db, &["甲", "乙"]);
    let id2 = submit_question_options(&db, &["乙", "甲"]);
    assert_ne!(
        id1, id2,
        "swapped options must not share a question row"
    );
    let rows = ApprovalQueue::new(&db).list(None).unwrap();
    assert_eq!(rows.len(), 2);
}

/// The key separates turns, payloads, and nothing else: same
/// turn and same payload reuses, a new turn or a changed payload
/// never collides.
#[test]
fn question_key_differs_across_turns_and_payloads() {
    let payload = AskUserPayload {
        question: "选哪个".into(),
        options: vec![
            AskOption {
                label: "甲".into(),
                description: String::new(),
            },
            AskOption {
                label: "乙".into(),
                description: String::new(),
            },
        ],
        allow_other: true,
    };
    assert_eq!(
        question_key("test", "c1", "turn-1", &payload),
        question_key("test", "c1", "turn-1", &payload)
    );
    assert_ne!(
        question_key("test", "c1", "turn-1", &payload),
        question_key("test", "c1", "turn-2", &payload)
    );
    let changed = AskUserPayload {
        options: vec![
            AskOption {
                label: "甲".into(),
                description: String::new(),
            },
            AskOption {
                label: "丙".into(),
                description: String::new(),
            },
        ],
        ..payload.clone()
    };
    assert_ne!(
        question_key("test", "c1", "turn-1", &payload),
        question_key("test", "c1", "turn-1", &changed),
        "changed options are a different question"
    );
    let swapped = AskUserPayload {
        options: vec![
            AskOption {
                label: "乙".into(),
                description: String::new(),
            },
            AskOption {
                label: "甲".into(),
                description: String::new(),
            },
        ],
        ..payload.clone()
    };
    assert_ne!(
        question_key("test", "c1", "turn-1", &payload),
        question_key("test", "c1", "turn-1", &swapped),
        "option order is significant"
    );
}
