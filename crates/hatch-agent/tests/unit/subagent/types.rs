use super::*;

#[test]
fn builtins_and_narrowing() {
    let r = TypeRegistry::builtin();
    assert_eq!(r.names(), vec!["explore", "execute", "research"]);
    let parent: Vec<String> = ["fs_read", "fs_write", "shell_run", "memory_search", "delegate"].iter().map(|s| s.to_string()).collect();
    assert_eq!(r.get("explore").unwrap().allowed(&parent), vec!["fs_read", "memory_search"]);
    assert_eq!(r.get("execute").unwrap().allowed(&parent).len(), 5);
    assert!(r.get("execute").unwrap().may_delegate());
    assert!(!r.get("explore").unwrap().may_delegate());
    // research may name web_search, but the parent lacks it → not granted.
    assert!(!r.get("research").unwrap().allowed(&parent).contains(&"web_search"));
}

#[test]
fn custom_types_from_markdown() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("reviewer.md"),
        "---\nname: reviewer\ndescription: 代码审查\ntools: [fs_read, fs_grep, shell_run]\nmax_steps: 99\n---\n只看不改。\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("plain.md"), "---\nname: plain\n---\n").unwrap();
    std::fs::write(dir.path().join("explore.md"), "---\nname: explore\n---\n").unwrap();
    std::fs::write(dir.path().join("broken.md"), "no frontmatter").unwrap();
    let mut r = TypeRegistry::builtin();
    let warnings = r.load_dir(dir.path());
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    let rev = r.get("reviewer").unwrap();
    assert_eq!(rev.max_steps, 64);
    assert_eq!(rev.instructions, "只看不改。");
    assert_eq!(rev.tools.as_ref().unwrap(), &vec!["fs_read".to_string(), "fs_grep".into(), "shell_run".into()]);
    // No tools line → read-only default, not "all tools".
    assert_eq!(r.get("plain").unwrap().tools.as_ref().unwrap().len(), READ_ONLY_TOOLS.len());
    assert_eq!(r.get("explore").unwrap().source, "builtin");
    assert!(parse_type("---\nname: x\nfoo: 1\n---\n", "t").is_err());
    assert!(parse_type("---\nname: bad name\n---\n", "t").is_err());
}
