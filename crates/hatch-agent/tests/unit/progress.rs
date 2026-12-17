use super::*;

#[test]
fn clip_redacts_and_shortens() {
    assert_eq!(clip("a\n  b   c", 10), "a b c");
    assert_eq!(clip("一二三四五六", 3), "一二三…");
    assert!(!clip("密码：hunter22x 其他", 50).contains("hunter22x"));
}
