use super::*;

#[test]
fn edit_requires_unique_exact_match() {
    assert_eq!(apply_edit("a = 1\nb = 2\n", "a = 1", "a = 3", false).unwrap(), "a = 3\nb = 2\n");
    assert!(apply_edit("x x", "x", "y", false).is_err());
    assert_eq!(apply_edit("x x", "x", "y", true).unwrap(), "y y");
    assert!(apply_edit("abc", "zzz", "y", false).is_err());
    assert!(apply_edit("abc", "", "y", false).is_err());
}
