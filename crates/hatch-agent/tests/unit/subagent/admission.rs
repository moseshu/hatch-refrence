use super::*;
use hatch_store::OptionalExtension;
use serde_json::json;

/// A database where `sa_1` and `sa_2` work for one conversation and `sa_9`
/// for another.
fn db() -> Db {
    let db = Db::open_in_memory().unwrap();
    for (run, chat) in [("sa_1", "chat:s1"), ("sa_2", "chat:s1"), ("sa_9", "chat:s9")] {
        lineage::record(&db.conn(), &format!("subagent:{run}"), chat, &now()).unwrap();
    }
    db
}

fn relay<'a>(db: &'a Db, run_id: &'a str) -> Relay<'a> {
    Relay { db, run_id, upstream: None }
}

/// A write of `item` to the desk at `place`, about to be made by `run`.
fn write(run: &str, tool: &str, place: &str, item: &str) -> ApprovalWire {
    let at = now();
    ApprovalWire {
        idempotency_key: format!("{tool}:{place}:{item}"),
        kind: tool.into(),
        class: "third_party_call".into(),
        title: tool.into(),
        preview: format!("{tool} {item}"),
        payload: json!({"place": place, "item": item}),
        reasons: vec![],
        origin: format!("subagent:{run}"),
        created_at: to_rfc3339(&at),
        expires_at: to_rfc3339(&(at + chrono::Duration::hours(1))),
        status: "approved".into(),
        result: String::new(),
        ledger: "in_progress".into(),
        note: AUTO_NOTE.into(),
        place: Some(WritePlace { place: Some(vec!["desk".into(), place.into()]), arguments_hash: item.into() }),
    }
}

fn ended(mut w: ApprovalWire, ledger: &str, status: &str) -> ApprovalWire {
    (w.ledger, w.status, w.result, w.place) = (ledger.into(), status.into(), "what it said".into(), None);
    w
}

fn state(db: &Db, key: &str) -> (ApprovalStatus, Option<String>) {
    let a = ApprovalQueue::new(db).by_key(key).unwrap().unwrap_or_else(|| panic!("no approval under {key}"));
    (a.status, ActionLedger::new(db).status(key).unwrap())
}

#[test]
fn a_write_is_on_record_before_the_child_makes_it() {
    let db = db();
    let first = write("sa_1", "file", "north", "one");
    assert_eq!(relay(&db, "sa_1").admit(&first), None);
    assert_eq!(state(&db, &first.idempotency_key), (ApprovalStatus::Approved, Some("in_progress".into())));

    // While it runs, no other child of the conversation writes there.
    for (tool, item) in [("send", "one"), ("file", "two")] {
        let why = relay(&db, "sa_2").admit(&write("sa_2", tool, "north", item)).expect("it has to wait");
        assert!(why.contains("正在执行"), "{why}");
    }
    assert_eq!(ApprovalQueue::new(&db).list(None).unwrap().len(), 1, "a refused one leaves nothing open");
    assert_eq!(relay(&db, "sa_2").admit(&write("sa_2", "send", "south", "one")), None);
    assert_eq!(relay(&db, "sa_9").admit(&write("sa_9", "send", "north", "one")), None);

    relay(&db, "sa_1").ended(&ended(first.clone(), "done", "executed"));
    assert_eq!(state(&db, &first.idempotency_key), (ApprovalStatus::Executed, Some("done".into())));
    assert_eq!(relay(&db, "sa_2").admit(&write("sa_2", "send", "north", "two")), None);
}

/// After an error, another child does not go on through another tool on a
/// grant of its own, whether the tools differ in kind or only by what the
/// payload names. The tool that failed may try a changed request.
#[test]
fn after_an_error_another_tool_has_to_ask() {
    let of_server = |run: &str, tool: &str, item: &str| {
        let mut w = write(run, tool, "north", item);
        w.kind = "mcp_call".into();
        w.payload = json!({"server": "desk", "tool": tool, "arguments": {"item": item}});
        w
    };
    let of_kind = |run: &str, tool: &str, item: &str| write(run, tool, "north", item);
    let ways: [&dyn Fn(&str, &str, &str) -> ApprovalWire; 2] = [&of_kind, &of_server];
    for way in ways {
        let db = db();
        let first = way("sa_1", "file", "one");
        assert_eq!(relay(&db, "sa_1").admit(&first), None);
        relay(&db, "sa_1").ended(&ended(first, "reported_error", "failed"));
        for item in ["one", "one.", "two"] {
            let why = relay(&db, "sa_2").admit(&way("sa_2", "send", item)).expect("it has to ask");
            assert!(why.contains("执行报错"), "{why}");
        }
        let corrected = way("sa_2", "file", "two");
        assert_eq!(relay(&db, "sa_2").admit(&corrected), None);
        relay(&db, "sa_2").ended(&ended(corrected, "done", "executed"));
        // That went well, but it is not what failed.
        assert!(relay(&db, "sa_2").admit(&way("sa_2", "send", "three")).is_some());
    }
}

/// A child that does not say where it writes, or whom it works for, does not
/// write.
#[test]
fn a_write_that_cannot_be_judged_is_refused() {
    let db = db();
    let mut nowhere = write("sa_1", "file", "north", "one");
    nowhere.place = None;
    assert!(relay(&db, "sa_1").admit(&nowhere).is_some());
    assert!(relay(&db, "sa_x").admit(&write("sa_x", "file", "north", "one")).is_some());
    assert!(ApprovalQueue::new(&db).list(None).unwrap().is_empty());
}

#[test]
fn an_end_is_recorded_as_far_as_it_is_known() {
    use ApprovalStatus::*;
    for (ledger, status, expected, attempt) in [
        ("done", "executed", Executed, "done"),
        ("reported_error", "failed", Failed, "reported_error"),
        ("reported_error", "executed", Executed, "reported_error"),
        ("failed", "failed", Failed, "failed"),
        ("failed", "pending", Pending, "failed"),
        ("in_progress", "needs_review", NeedsReview, "in_progress"),
        ("in_progress", "approved", NeedsReview, "in_progress"),
    ] {
        let db = db();
        let w = write("sa_1", "file", "north", "one");
        assert_eq!(relay(&db, "sa_1").admit(&w), None);
        relay(&db, "sa_1").ended(&ended(w.clone(), ledger, status));
        let now_at = state(&db, &w.idempotency_key);
        assert_eq!(now_at, (expected, Some(attempt.to_string())), "{ledger}/{status}");
        // Told again, with the result of the run, it stays so.
        replay(&db, "sa_1", &[ended(w.clone(), ledger, status)], &now());
        assert_eq!(state(&db, &w.idempotency_key), now_at, "{ledger}/{status} again");
    }
}

/// Nobody hears from a child that died in the middle of a write.
#[test]
fn what_a_gone_child_was_doing_is_unknown() {
    let db = db();
    let (mine, other) = (write("sa_1", "file", "north", "one"), write("sa_2", "file", "south", "one"));
    let done = write("sa_1", "file", "east", "one");
    for (run, w) in [("sa_1", &mine), ("sa_2", &other), ("sa_1", &done)] {
        assert_eq!(relay(&db, run).admit(w), None);
    }
    relay(&db, "sa_1").ended(&ended(done.clone(), "done", "executed"));
    assert_eq!(settle_left(&db, "sa_1", &now()).unwrap(), 1);
    assert_eq!(state(&db, &mine.idempotency_key).0, ApprovalStatus::NeedsReview);
    assert_eq!(state(&db, &done.idempotency_key).0, ApprovalStatus::Executed);
    assert_eq!(state(&db, &other.idempotency_key).0, ApprovalStatus::Approved, "that one still runs");
    assert_eq!(settle_left(&db, "sa_1", &now()).unwrap(), 0);

    let why = relay(&db, "sa_2").admit(&write("sa_2", "send", "north", "one")).expect("it may have happened");
    assert!(why.contains("结果未知"), "{why}");
}

/// The result of a run brings what was not admitted here: proposals, and,
/// from an older child, attempts. An attempt is never proposed anew.
#[test]
fn a_replay_keeps_how_far_each_approval_came() {
    let db = db();
    let older = |item: &str, status: &str| {
        let mut w = ended(write("sa_1", "file", "north", item), "", status);
        w.place = None;
        w
    };
    let unknown = older("one", "needs_review");
    let done = older("two", "executed");
    let mut waiting = write("sa_1", "send", "south", "three");
    (waiting.ledger, waiting.status) = (String::new(), "pending".into());
    let ids = replay(&db, "sa_1", &[unknown.clone(), done.clone(), waiting.clone()], &now());
    assert_eq!(ids.len(), 3);
    assert_eq!(state(&db, &unknown.idempotency_key), (ApprovalStatus::NeedsReview, Some("in_progress".into())));
    assert_eq!(state(&db, &done.idempotency_key), (ApprovalStatus::Executed, Some("done".into())));
    assert_eq!(state(&db, &waiting.idempotency_key), (ApprovalStatus::Pending, None));
}

/// The child could not know what else its conversation left open. The user
/// is told when its proposal arrives.
#[test]
fn a_replayed_proposal_shows_what_stands_against_it_here() {
    let db = db();
    let open = write("sa_2", "file", "north", "one");
    assert_eq!(relay(&db, "sa_2").admit(&open), None);
    settle_left(&db, "sa_2", &now()).unwrap();
    let q = ApprovalQueue::new(&db);
    let earlier = q.by_key(&open.idempotency_key).unwrap().unwrap().id;

    for (run, told) in [("sa_1", true), ("sa_9", false)] {
        let mut w = write(run, "send", "north", run);
        (w.ledger, w.status) = ("failed".into(), "pending".into());
        let id = replay(&db, run, &[w], &now()).remove(0);
        let a = q.get(&id).unwrap();
        assert_eq!(a.status, ApprovalStatus::Pending, "{run}");
        assert_eq!(a.reasons.iter().any(|r| r.contains(&earlier)), told, "{run}: {:?}", a.reasons);
        assert_eq!(q.shown_risks(&id).unwrap().len(), usize::from(told), "{run}");
    }
}

/// Two runs may give two actions one key, not knowing of each other.
#[test]
fn a_key_taken_by_another_origin_is_another_action() {
    let db = db();
    let first = write("sa_9", "file", "north", "one");
    assert_eq!(relay(&db, "sa_9").admit(&first), None);
    let second = write("sa_1", "file", "north", "one");
    assert_eq!(relay(&db, "sa_1").admit(&second), None);
    let scoped = format!("{}#origin:subagent:sa_1", second.idempotency_key);
    relay(&db, "sa_1").ended(&ended(second, "done", "executed"));
    assert_eq!(state(&db, &scoped).0, ApprovalStatus::Executed);
    assert_eq!(state(&db, &first.idempotency_key).0, ApprovalStatus::Approved);

    // One proposal of a conversation is not put to the user twice, but
    // another conversation's is not touched.
    let waiting = |run: &str| {
        let mut w = write(run, "send", "south", "two");
        (w.ledger, w.status) = (String::new(), "pending".into());
        replay(&db, run, &[w], &now()).remove(0)
    };
    let one = waiting("sa_1");
    assert_eq!(waiting("sa_2"), one);
    assert_ne!(waiting("sa_9"), one);
}

/// The process above, as a nested one sees it.
struct Above {
    refuses: bool,
    heard: Mutex<Vec<String>>,
}

impl Upstream for Above {
    fn admit(&self, _db: &Db, a: &Approval, _place: &WritePlace) -> Result<std::result::Result<(), String>> {
        self.heard.lock().unwrap().push(format!("admit {}", a.status.as_str()));
        Ok(if self.refuses { Err("open further up".into()) } else { Ok(()) })
    }
    fn ended(&self, _db: &Db, a: &Approval) {
        self.heard.lock().unwrap().push(format!("ended {}", a.status.as_str()));
    }
}

#[test]
fn a_nested_write_is_admitted_all_the_way_up() {
    for refuses in [false, true] {
        let db = db();
        let above = Arc::new(Above { refuses, heard: Mutex::default() });
        let relay = Relay { db: &db, run_id: "sa_1", upstream: Some(above.clone()) };
        let w = write("sa_1", "file", "north", "one");
        let refused = relay.admit(&w);
        if refuses {
            assert_eq!(refused.as_deref(), Some("open further up"));
            assert_eq!(state(&db, &w.idempotency_key), (ApprovalStatus::Pending, Some("failed".into())));
            assert_eq!(*above.heard.lock().unwrap(), ["admit approved", "ended pending"]);
        } else {
            assert_eq!(refused, None);
            relay.ended(&ended(w.clone(), "in_progress", "needs_review"));
            assert_eq!(state(&db, &w.idempotency_key).0, ApprovalStatus::NeedsReview);
            assert_eq!(*above.heard.lock().unwrap(), ["admit approved", "ended needs_review"]);
        }
    }
}

/// A run below `sa_1` reports through it, and is traced to the conversation.
#[test]
fn a_nested_run_acts_for_the_same_conversation() {
    let db = db();
    let below = write("sa_below", "file", "north", "one");
    assert_eq!(relay(&db, "sa_1").admit(&below), None);
    assert!(relay(&db, "sa_2").admit(&write("sa_2", "send", "north", "one")).is_some());
    // It goes with the child it ran in.
    assert_eq!(settle_left(&db, "sa_1", &now()).unwrap(), 1);
    assert_eq!(state(&db, &below.idempotency_key).0, ApprovalStatus::NeedsReview);
}

#[test]
fn a_child_writes_only_on_the_parents_word() {
    let child = Db::open_in_memory().unwrap();
    let q = ApprovalQueue::new(&child);
    let w = write("sa_1", "file", "north", "one");
    let id = q
        .submit(&proposal(&w, ActionClass::ThirdPartyCall, w.idempotency_key.clone()), &now())
        .unwrap()
        .id()
        .to_string();
    let (a, place) = (q.get(&id).unwrap(), w.place.clone().unwrap());
    for refused in [None, Some("not now".to_string())] {
        let answers = Answers::default();
        // Left over from an earlier attempt; it is not the answer to this one.
        answers.put(w.idempotency_key.clone(), Some("stale".into()));
        let (from_parent, word) = (answers.clone(), refused.clone());
        let parent = ParentLedger {
            tell: move |event: &super::super::ChildEvent| {
                let super::super::ChildEvent::Admit { approval } = event else { panic!("{event:?}") };
                assert!(approval.place.is_some());
                from_parent.put(approval.idempotency_key.clone(), word.clone());
            },
            answers,
        };
        assert_eq!(parent.admit(&child, &a, &place).unwrap(), refused.map_or(Ok(()), Err));
    }
    assert_eq!(Answers::default().wait("k", Duration::from_millis(10)), None, "no word is no permission");
}

#[test]
fn an_unknown_class_is_not_brought_in() {
    let db = db();
    let mut w = write("sa_1", "file", "north", "one");
    w.class = "harmless".into();
    assert!(relay(&db, "sa_1").admit(&w).is_some());
    assert!(replay(&db, "sa_1", &[w], &now()).is_empty());
    let noted: Option<String> = db
        .conn()
        .query_row("SELECT detail FROM audit WHERE event = 'approval_replay_failed'", [], |r| r.get(0))
        .optional()
        .unwrap();
    assert!(noted.is_some_and(|n| n.contains("harmless")));
}
