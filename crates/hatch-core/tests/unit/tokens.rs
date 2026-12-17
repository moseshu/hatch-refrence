use super::*;

#[test]
fn ascii_is_quarter() {
    assert_eq!(estimate_tokens("abcdefgh"), 2);
    assert_eq!(estimate_tokens(""), 0);
    assert_eq!(estimate_tokens("abc"), 1);
}

#[test]
fn chinese_counts_per_char() {
    // chars/4 would say 2; real tokenizers say ~8.
    assert_eq!(estimate_tokens("明天下午三点开会"), 8);
    assert_eq!(estimate_tokens("会议 meeting"), 2 + 2);
    assert_eq!(estimate_tokens("，。"), 2);
}
