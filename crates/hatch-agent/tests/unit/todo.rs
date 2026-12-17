use super::*;

#[test]
fn parses_and_repairs_keys() {
    let args = json!({"items": [
        {"subject": "写测试", "state": "done"},
        {"content": "跑回归", "status": "doing", "active_form": "正在跑回归"},
        {"text": "发 PR", "status": "todo"},
    ]});
    let items = parse_todos(&args).unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].status, TodoStatus::Completed);
    assert_eq!(items[1].status, TodoStatus::InProgress);
    assert_eq!(items[1].display(), "正在跑回归");
    assert_eq!(items[2].status, TodoStatus::Pending);
    assert_eq!(summary(&items), "1/3 完成 · 正在：正在跑回归");
}

#[test]
fn rejects_bad_status_with_fix_hint() {
    let args = json!({"todos": [{"content": "x", "status": "blocked"}]});
    let err = parse_todos(&args).unwrap_err();
    assert!(err.contains("pending / in_progress / completed"));
}

#[test]
fn rejects_missing_array_and_content() {
    assert!(parse_todos(&json!({})).is_err());
    assert!(parse_todos(&json!({"todos": [{"status": "pending"}]})).is_err());
}
