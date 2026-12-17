use super::*;

#[test]
fn tokenizes_mixed_text() {
    let t = tokenize("下午开会 Meeting@3pm，见 bob@x.com");
    assert!(t.contains(&"开会".to_string()));
    assert!(t.contains(&"会".to_string()));
    assert!(t.contains(&"meeting@3pm".to_string()));
    assert!(t.contains(&"bob@x.com".to_string()));
    assert!(!t.iter().any(|x| x == "，"));
}

#[test]
fn chinese_bm25_prefers_bigram_matches() {
    let idx = Bm25Index::build(vec![
        ("a", "用户喜欢简短的回复，不要客套".to_string()),
        ("b", "张总是重要客户，邮件要当天回复".to_string()),
        ("c", "每周一上午有部门例会".to_string()),
    ]);
    let hits = idx.query("回复风格要简短", 3);
    assert_eq!(hits[0].0, "a");
    let hits = idx.query("例会时间", 3);
    assert_eq!(hits[0].0, "c");
    assert!(idx.query("zzz", 3).is_empty());
}

#[test]
fn english_words() {
    let idx = Bm25Index::build(vec![
        ("x", "Alice prefers morning meetings".to_string()),
        ("y", "Bob owns the budget".to_string()),
    ]);
    assert_eq!(idx.query("who owns budget?", 1)[0].0, "y");
}
