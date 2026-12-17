use super::*;
use std::os::unix::fs::symlink;

fn ws() -> (tempfile::TempDir, Workspace) {
    let d = tempfile::tempdir().unwrap();
    let w = Workspace::new(d.path()).unwrap();
    (d, w)
}

#[test]
fn resolves_inside_and_refuses_escapes() {
    let (_d, w) = ws();
    assert_eq!(w.resolve("a/b.txt").unwrap(), w.root().join("a/b.txt"));
    assert_eq!(w.resolve("./a/../b.txt").unwrap(), w.root().join("b.txt"));
    assert!(w.resolve("../outside").is_err());
    assert!(w.resolve("a/../../x").is_err());
    assert!(w.resolve("/etc/passwd").is_err());
    assert!(w.resolve(&w.root().join("ok").display().to_string()).is_ok());
    assert!(Workspace::new(Path::new("/")).is_err());
}

#[test]
fn symlinks_pointing_outside_are_refused() {
    let (_d, w) = ws();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), "CANARY").unwrap();
    symlink(outside.path(), w.root().join("link")).unwrap();
    assert!(w.resolve("link/secret").is_err());
    symlink(outside.path().join("secret"), w.root().join("file-link")).unwrap();
    assert!(w.read_bytes("file-link", 100).is_err());
    assert!(w.write_atomic("file-link", b"x").is_err());
    assert_eq!(std::fs::read_to_string(outside.path().join("secret")).unwrap(), "CANARY");
    // Links that stay inside are fine to traverse.
    std::fs::create_dir(w.root().join("real")).unwrap();
    symlink(w.root().join("real"), w.root().join("inner")).unwrap();
    assert!(w.resolve("inner/x").is_ok());
}

#[test]
fn atomic_write_and_read_back() {
    let (_d, w) = ws();
    w.write_atomic("dir/new.txt", "你好".as_bytes()).unwrap();
    assert_eq!(w.read_bytes("dir/new.txt", 100).unwrap().unwrap(), "你好".as_bytes());
    assert!(w.read_bytes("missing", 10).unwrap().is_none());
    assert!(w.read_bytes("dir/new.txt", 2).is_err(), "size limit");
    w.remove_file("dir/new.txt").unwrap();
    assert!(!w.root().join("dir/new.txt").exists());
}
