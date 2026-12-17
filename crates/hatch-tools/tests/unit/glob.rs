use super::*;

#[test]
fn globs() {
    assert!(glob_match("src/*.rs", "src/lib.rs"));
    assert!(!glob_match("src/*.rs", "src/a/lib.rs"));
    assert!(glob_match("**/*.rs", "src/a/lib.rs"));
    assert!(glob_match("**/*.rs", "lib.rs"));
    assert!(glob_match("docs/**", "docs/a/b.md"));
    assert!(glob_match("?.txt", "a.txt"));
    assert!(!glob_match("*.md", "notes.txt"));
}

#[test]
fn walk_skips_noise_and_symlinks() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("src/sub")).unwrap();
    std::fs::create_dir_all(d.path().join(".git")).unwrap();
    std::fs::write(d.path().join("src/sub/a.rs"), "x").unwrap();
    std::fs::write(d.path().join(".git/HEAD"), "x").unwrap();
    std::os::unix::fs::symlink("/etc", d.path().join("etc-link")).unwrap();
    let (all, truncated) = walk(d.path(), 10, 100);
    assert!(!truncated);
    let names: Vec<String> = all.iter().map(|(p, _)| p.strip_prefix(d.path()).unwrap().display().to_string()).collect();
    assert!(names.contains(&"src/sub/a.rs".to_string()));
    assert!(!names.iter().any(|n| n.contains(".git") || n.contains("etc-link")));
    assert!(walk(d.path(), 10, 1).1);
}
