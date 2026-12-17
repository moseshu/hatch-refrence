use super::*;

#[test]
fn handoff_numbers_are_parsed_in_order() {
    let t = "[sub-agent sa_1 · type explore · status completed]\nConclusion:\n3\nProcess excerpt…\n\n[sub-agent sa_2]\nConclusion:\n1\n\n[sub-agent sa_3]\nConclusion:\n4";
    assert_eq!(handoff_numbers(t), vec![3, 1, 4]);
}
