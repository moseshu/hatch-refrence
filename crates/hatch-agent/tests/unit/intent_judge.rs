use super::*;

#[test]
fn deny_without_citation_downgrades() {
    let j = parse_judgement(
        r#"{"verdict":"deny","reason":"不对","cited_intent":"","cited_field":""}"#,
        "把周报发给张总",
    )
    .unwrap();
    assert_eq!(j.verdict, IntentVerdict::Uncertain);
    assert_eq!(j.failure, Some(IntentFailure::AmbiguousIntent));
}

#[test]
fn deny_with_verbatim_citation_stands() {
    let j = parse_judgement(
        r#"{"verdict":"deny","reason":"收件人是李四不是张总","cited_intent":"发给张总","cited_field":"to"}"#,
        "把周报发给张总",
    )
    .unwrap();
    assert_eq!(j.verdict, IntentVerdict::Deny);
    assert_eq!(j.failure, None);
}

#[test]
fn garbage_is_judge_unavailable_not_allow() {
    assert!(parse_judgement("not json", "x").is_err());
}
