use super::*;

#[test]
fn shows_only_changed_hunks() {
    let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
    let new = "a\nb\nc\nD\ne\nf\ng\nh\ni\nj\nk\n";
    let d = unified("x.txt", Some(old), new, 1);
    assert!(d.contains("-d\n+D\n"), "{d}");
    assert!(d.contains("+k\n"));
    assert!(!d.contains(" a\n"), "far context is omitted: {d}");
    assert_eq!(d.matches("@@").count(), 2);
}

#[test]
fn new_file_and_no_change() {
    assert!(unified("n.txt", None, "x\n", 2).contains("+x"));
    assert!(unified("n.txt", Some("x\n"), "x\n", 2).contains("没有变化"));
}
