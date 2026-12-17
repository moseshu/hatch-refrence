use super::*;
use hatch_store::Db;

fn ctx(db: &Db) -> ToolContext<'_> {
    ToolContext {
        turn_id: String::new(),
        db,
        now: hatch_core::time::now(),
        tz: chrono_tz::Asia::Shanghai,
        user_email: "u@example.invalid".into(),
        user_name: "U".into(),
        origin: "chat:t".into(),
        tainted: false,
        call_id: "c".into(),
        cancel: hatch_core::CancelToken::new(),
        intent_review: None,
    }
}

fn ws_with(files: &[(&str, &str)]) -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in files {
        let p = dir.path().join(name);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, content).unwrap();
    }
    let ws = Workspace::new(dir.path()).unwrap();
    (dir, ws)
}

#[test]
fn fs_read_caps_long_lines_and_guides_past_end() {
    let long = "x".repeat(2000);
    let (_d, ws) = ws_with(&[("a.txt", &format!("short\n{long}\n"))]);
    let db = Db::open_in_memory().unwrap();
    let tool = FsRead { ws };
    let out = tool.call(&json!({"path": "a.txt"}), &ctx(&db)).unwrap();
    assert!(out.content.contains("line has 2000 chars"), "{}", out.content);
    let out = tool.call(&json!({"path": "a.txt", "start_line": 99}), &ctx(&db)).unwrap();
    assert!(out.content.contains("is past the end"), "{}", out.content);
    let e = tool.call(&json!({"path": "missing.txt"}), &ctx(&db)).unwrap_err();
    assert!(e.to_string().contains("fs_list"), "{e}");
}

#[test]
fn fs_list_glob_grep_carry_counts_and_guidance() {
    let (_d, ws) = ws_with(&[("a.txt", "hello world\n"), ("sub/b.txt", "hello again\n")]);
    let db = Db::open_in_memory().unwrap();
    let out = FsList { ws: ws.clone() }.call(&json!({}), &ctx(&db)).unwrap();
    assert!(out.content.contains("2 entries") || out.content.contains("3 entries"), "{}", out.content);
    let out = FsGlob { ws: ws.clone() }.call(&json!({"pattern": "**/*.txt"}), &ctx(&db)).unwrap();
    assert!(out.content.contains("2 files total"), "{}", out.content);
    let out = FsGlob { ws: ws.clone() }.call(&json!({"pattern": "**/*.rs"}), &ctx(&db)).unwrap();
    assert!(out.content.contains("Suggestion"), "{}", out.content);
    let out = FsGrep { ws: ws.clone() }.call(&json!({"pattern": "hello"}), &ctx(&db)).unwrap();
    assert!(out.content.contains("2 matches total"), "{}", out.content);
    let out = FsGrep { ws }.call(&json!({"pattern": "absent"}), &ctx(&db)).unwrap();
    assert!(out.content.contains("ignore_case"), "{}", out.content);
}
