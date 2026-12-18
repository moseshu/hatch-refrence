use super::*;

#[test]
fn fills_name_and_drops_header() {
    let b = behavior("Moses");
    assert!(b.starts_with("# Behaviour Spec"));
    assert!(b.contains("Moses's personal assistant"));
    assert!(!b.contains("{user_name}"));
    assert_eq!(prompt_version().len(), 12);
}


