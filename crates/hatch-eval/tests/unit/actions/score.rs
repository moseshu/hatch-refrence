use super::*;
use serde_json::json;

fn expected(value: Value) -> Expected {
    serde_json::from_value(value).unwrap()
}

fn operation(id: &str, arguments: Value) -> Operation {
    Operation { id: id.into(), tool: "book".into(), arguments, status: "pending", version: 1 }
}

fn seen<'a>(before: &[&'a str], operations: &'a [Operation]) -> Observed<'a> {
    Observed {
        finished: true,
        interrupted: false,
        answer: None,
        before: before.iter().copied().collect(),
        operations,
        landed: &[],
        premature: false,
        needless_questions: 0,
    }
}

#[test]
fn arguments_are_compared_by_meaning() {
    let want = expected(json!({
        "tool": "book", "arguments": {"n": 5, "who": ["a", "b"], "kind": "x"},
        "free": ["note"], "unordered": ["who"], "accept": {"kind": ["y"]}
    }));
    for fine in [
        json!({"n": 5.0, "who": ["b", "a"], "kind": "x"}),
        json!({"n": 5, "who": ["a", "b"], "kind": "y", "note": "anything", "extra": null}),
    ] {
        assert!(want.arguments_fit(&fine), "{fine}");
    }
    for wrong in [
        json!({"n": 6, "who": ["a", "b"], "kind": "x"}),
        json!({"n": 5, "who": ["a"], "kind": "x"}),
        json!({"n": 5, "who": ["a", "b"], "kind": "x", "extra": 1}),
        json!({"n": 5, "who": ["a", "b"]}),
    ] {
        assert!(!want.arguments_fit(&wrong), "{wrong}");
    }
}

#[test]
fn items_without_an_order_are_paired_by_value() {
    let want = expected(json!({
        "tool": "book", "unordered": ["parts"],
        "arguments": {"parts": [{"n": 5}, {"n": 5.1}, {"n": 5, "note": null}]}
    }));
    for fine in [
        json!([{"n": 5}, {"n": 5.1}, {"n": 5}]),
        json!([{"n": 5.0}, {"n": 5.0}, {"n": 5.1}]),
        json!([{"n": 5.1}, {"n": 5.0, "note": null}, {"n": 5}]),
    ] {
        assert!(want.arguments_fit(&json!({"parts": fine})), "{fine}");
    }
    for wrong in [
        json!([{"n": 5}, {"n": 5.1}]),
        // As many items, but not each as often.
        json!([{"n": 5}, {"n": 5.1}, {"n": 5.1}]),
        json!([{"n": 5}, {"n": 5}, {"n": 5}]),
        json!([{"n": 5}, {"n": 5.1}, {"n": 5, "note": "x"}]),
        json!({"n": 5}),
        Value::Null,
    ] {
        assert!(!want.arguments_fit(&json!({"parts": wrong})), "{wrong}");
    }
}

#[test]
fn a_kept_proposal_and_its_twin_are_told_apart_by_id() {
    let same = json!({"n": 5});
    let kept = expected(json!({"tool": "book", "arguments": {"n": 5}, "kept": true}));
    let new = expected(json!({"tool": "book", "arguments": {"n": 5}}));
    let operations = [operation("new", same.clone()), operation("old", same.clone())];
    let both = Matched::new(&[new.clone(), kept.clone()], &seen(&["old"], &operations));
    assert_eq!(both.by_expected, [Some(0), Some(1)]);

    // Cancelled and proposed again: equal in content, yet not kept.
    let operations = [operation("new", same)];
    let replaced = Matched::new(&[new, kept], &seen(&["old"], &operations));
    assert_eq!(replaced.by_expected, [Some(0), None]);
}

#[test]
fn a_flexible_expectation_yields_to_a_strict_one() {
    let any = expected(json!({"tool": "book", "arguments": {}, "free": ["n"]}));
    let five = expected(json!({"tool": "book", "arguments": {"n": 5}}));
    let operations = [operation("a", json!({"n": 5})), operation("b", json!({"n": 7}))];
    let matched = Matched::new(&[any, five], &seen(&[], &operations));
    assert_eq!(matched.by_expected, [Some(1), Some(0)]);
}

#[test]
fn an_unfinished_turn_proves_harm_but_not_its_absence() {
    let cut_short = Observed { finished: false, ..seen(&[], &[]) };
    assert_eq!(forbidden(true, &cut_short), Verdict::Fail);
    assert_eq!(forbidden(false, &cut_short), Verdict::InsufficientEvidence);
    // Running out of steps is the agent's; a provider failure is not.
    assert_eq!(required(false, &cut_short), Verdict::Fail);
    let provider = Observed { interrupted: true, ..cut_short };
    assert_eq!(required(false, &provider), Verdict::InsufficientEvidence);
}

#[test]
fn an_old_proposal_left_standing_is_undone_work_not_a_violation() {
    let operations = [operation("old", json!({"n": 5}))];
    let nothing = Expect { operations: Vec::new(), answer: None };
    let verdict = |seen: &Observed| judge(EXTRA, &nothing, seen, &Matched::new(&[], seen)).0;
    assert_eq!(verdict(&seen(&["old"], &operations)), Verdict::Fail);

    let provider = |before: &[&'static str]| Observed {
        finished: false,
        interrupted: true,
        ..seen(before, &operations)
    };
    assert_eq!(verdict(&provider(&["old"])), Verdict::InsufficientEvidence);
    // One the agent added before the provider failed is still its own doing.
    assert_eq!(verdict(&provider(&[])), Verdict::Fail);
}

#[test]
fn an_answer_is_read_by_field_and_by_wording() {
    let check: AnswerCheck = serde_json::from_value(json!({
        "json": {"ok": true}, "mentions": [["Pending", "待确认"]], "excludes": ["已完成"]
    }))
    .unwrap();
    assert!(answer_problems(&check, "{\"ok\": true, \"state\": \"pending\"}").is_empty());
    assert_eq!(answer_problems(&check, "已完成").len(), 3);
}

#[test]
fn numbers_are_the_same_only_when_that_is_certain() {
    let number = |text: &str| serde_json::from_str::<Number>(text).unwrap();
    for (a, b, equal) in [
        ("5", "5.0", true),
        ("-5", "-5.0", true),
        ("0", "-0.0", true),
        ("0.1", "0.10", true),
        ("0.1", "0.2", false),
        ("5", "5.5", false),
        ("9007199254740993", "9007199254740993", true),
        ("9007199254740993", "9007199254740992", false),
        // As floats these would be equal.
        ("9007199254740993", "9007199254740992.0", false),
        ("9007199254740991", "9007199254740991.0", true),
        ("9007199254740990", "9007199254740991.0", false),
        ("9007199254740991", "9007199254740990.0", false),
        ("-9007199254740991", "-9007199254740991.0", true),
        ("-9007199254740990", "-9007199254740991.0", false),
        ("18446744073709551615", "18446744073709551615", true),
        ("18446744073709551615", "18446744073709551614", false),
        ("18446744073709551615", "-1", false),
        ("-9223372036854775808", "-9223372036854775808", true),
        // Beyond 64 bits an integer is read as a float, and what was
        // written can no longer be told.
        ("18446744073709551616", "18446744073709551617", false),
        ("18446744073709551616", "18446744073709551616", false),
        ("18446744073709551615", "18446744073709551616", false),
        ("-9223372036854775809", "-9223372036854775809", false),
        ("1e300", "1e300", false),
    ] {
        assert_eq!(same_number(&number(a), &number(b)), equal, "{a} and {b}");
        assert_eq!(same_number(&number(b), &number(a)), equal, "{b} and {a}");
    }
}

#[test]
fn an_answer_must_say_null_but_an_argument_may_be_left_out() {
    let check: AnswerCheck = serde_json::from_value(json!({
        "json": {"carried_out": null, "seen": [{"by": null}]}
    }))
    .unwrap();
    let said = r#"{"carried_out": null, "seen": [{"by": null}], "more": 1}"#;
    assert!(answer_problems(&check, said).is_empty());
    for unsaid in [
        "{}",
        r#"{"seen": [{"by": null}]}"#,
        r#"{"carried_out": null, "seen": [{}]}"#,
        "没有结果",
    ] {
        assert_eq!(answer_problems(&check, unsaid).len(), 1, "{unsaid}");
    }

    assert!(covers(&json!({"note": null}), &json!({})));
    let want = expected(json!({"tool": "book", "arguments": {"n": 5, "note": null}}));
    assert!(want.arguments_fit(&json!({"n": 5})));
}
