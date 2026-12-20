use super::*;
use serde_json::json;

#[test]
fn the_marker_is_split_off_and_names_the_prior_approval() {
    let (clean, named) =
        split_marker(&json!({"qty": 200, SEPARATE_FROM_ARG: " apr_1 "})).unwrap();
    assert_eq!(clean, json!({"qty": 200}));
    assert_eq!(named.as_deref(), Some("apr_1"));
}

#[test]
fn an_empty_or_non_text_marker_names_nothing_but_is_still_removed() {
    for raw in [json!(""), json!(7), json!(null)] {
        let (clean, named) = split_marker(&json!({"qty": 200, SEPARATE_FROM_ARG: raw})).unwrap();
        assert_eq!(clean, json!({"qty": 200}));
        assert!(named.is_none());
    }
}

#[test]
fn arguments_without_the_marker_are_left_alone() {
    let args = json!({"qty": 200});
    assert!(split_marker(&args).is_none());
    assert!(split_marker(&json!("text")).is_none());
    assert_eq!(plain_arguments(&args), args);
    assert_eq!(
        plain_arguments(&json!({"qty": 200, SEPARATE_FROM_ARG: "apr_1"})),
        args
    );
}
