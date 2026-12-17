use super::*;

#[test]
fn punctuation_and_case_do_not_matter_meaning_changes_do() {
    assert_eq!(similarity("喜欢简短的回复。", "喜欢简短的回复"), 1.0);
    assert_eq!(similarity("Prefers SHORT replies", "prefers short replies!"), 1.0);
    assert!(similarity("周三下午不开会", "周三下午可以开会") < 0.75);
    assert!(similarity("回复邮件请用中文，语气简洁", "回复邮件请用中文，语气要简洁") > 0.85);
    assert_eq!(similarity("", "abc"), 0.0);
}
