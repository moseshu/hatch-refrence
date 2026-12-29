use super::*;
use serde_json::json;

fn call<'a>(name: &'a str, args: &'a serde_json::Value, content: &'a str, read_only: bool) -> ObservedCall<'a> {
    ObservedCall {
        name,
        arguments: args,
        content,
        read_only,
        failed: hatch_tools::verification::result_reports_error(content),
        kind: None,
    }
}

#[test]
fn read_only_streak_notes_once_at_threshold() {
    let mut t = StreakTracker::new();
    let args = json!({"query": "x"});
    for _ in 0..READ_ONLY_STREAK_NOTE_AT - 1 {
        t.observe_step(&[call("web_search", &args, "results", true)]);
        assert!(t.take_note().is_none());
    }
    t.observe_step(&[call("web_search", &args, "results", true)]);
    let note = t.take_note().expect("note at threshold");
    assert!(note.contains("Convergence reminder"));
    assert!(t.take_note().is_none(), "note fires once");
    assert!(!t.force_wrapup());
}

#[test]
fn progress_resets_read_only_streak() {
    let mut t = StreakTracker::new();
    let args = json!({"query": "x"});
    for _ in 0..READ_ONLY_STREAK_NOTE_AT - 1 {
        t.observe_step(&[call("web_search", &args, "results", true)]);
    }
    t.observe_step(&[call("write_file", &args, "ok", false)]);
    for _ in 0..READ_ONLY_STREAK_NOTE_AT - 1 {
        t.observe_step(&[call("web_search", &args, "results", true)]);
    }
    assert!(t.take_note().is_none(), "streak restarted after progress");
}

#[test]
fn same_host_errors_note_then_wrapup() {
    let mut t = StreakTracker::new();
    let args = json!({"url": "https://blocked.example/page"});
    let err = "ERROR: policy denied: [policy_denied] 被安全策略拒绝";
    t.observe_step(&[call("fetch_url", &args, err, true)]);
    assert!(t.take_note().is_none());
    t.observe_step(&[call("fetch_url", &args, err, true)]);
    let note = t.take_note().expect("note at 2");
    assert!(note.contains("blocked.example"));
    assert!(!t.force_wrapup());
    t.observe_step(&[call("fetch_url", &args, err, true)]);
    assert!(t.force_wrapup(), "wrapup at 3");
}

#[test]
fn transient_errors_get_a_retry_budget() {
    let mut t = StreakTracker::new();
    let args = json!({"path": "data/inventory.md"});
    let err = "ERROR: [transient] connector error: 503。临时故障：……";
    t.observe_step(&[call("fs_read", &args, err, true)]);
    assert!(t.take_note().is_none());
    t.observe_step(&[call("fs_read", &args, err, true)]);
    let note = t.take_note().expect("note at 2");
    assert!(note.contains("retry the same call"), "{note}");
    assert!(!note.contains("unlikely to help"), "{note}");
    t.observe_step(&[call("fs_read", &args, err, true)]);
    assert!(!t.force_wrapup(), "a third transient failure still retries");
    t.observe_step(&[call("fs_read", &args, err, true)]);
    assert!(t.force_wrapup(), "wrapup at {TRANSIENT_WRAPUP_AT}");
}

#[test]
fn transient_streak_clears_on_success() {
    let mut t = StreakTracker::new();
    let args = json!({"path": "data/inventory.md"});
    let err = "ERROR: [transient] connector error: 503";
    t.observe_step(&[call("fs_read", &args, err, true)]);
    t.observe_step(&[call("fs_read", &args, err, true)]);
    t.observe_step(&[call("fs_read", &args, "共 12 行\n...", true)]);
    assert!(!t.force_wrapup());
    for _ in 0..TRANSIENT_WRAPUP_AT - 1 {
        t.observe_step(&[call("fs_read", &args, err, true)]);
    }
    assert!(!t.force_wrapup(), "streak restarted after success");
}

#[test]
fn different_hosts_do_not_accumulate() {
    // The Qwen paper-trace shape: several sources fail in a row,
    // a later source works. Must never trip the breaker.
    let mut t = StreakTracker::new();
    let err = "ERROR: Connection Failed: tls connection init failed";
    for host in ["a.example", "b.example", "c.example", "d.example"] {
        let args = json!({"url": format!("https://{host}/p")});
        t.observe_step(&[call("fetch_url", &args, err, true)]);
        assert!(!t.force_wrapup());
    }
    let args = json!({"url": "https://e.example/p"});
    t.observe_step(&[call("fetch_url", &args, "HTTP 200 content", true)]);
    assert!(!t.force_wrapup());
}

#[test]
fn success_clears_error_streak() {
    let mut t = StreakTracker::new();
    let args = json!({"url": "https://flaky.example/p"});
    let err = "ERROR: Connection Failed: reset";
    t.observe_step(&[call("fetch_url", &args, err, true)]);
    t.observe_step(&[call("fetch_url", &args, err, true)]);
    let _ = t.take_note();
    t.observe_step(&[call("fetch_url", &args, "HTTP 200 ok", true)]);
    t.observe_step(&[call("fetch_url", &args, err, true)]);
    t.observe_step(&[call("fetch_url", &args, err, true)]);
    assert!(!t.force_wrapup(), "streak restarted after success");
}

#[test]
fn blocked_pages_count_toward_the_breaker() {
    // A browser refusal arrives as a successful result carrying
    // the ⚠ [blocked] banner; same host three times is a wall.
    let mut t = StreakTracker::new();
    let args = json!({"url": "https://walled.example/search"});
    let page = "浏览器会话 bs_1（profile main），HTTP 200\n⚠ [blocked] 网站拒绝了访问（access denied）。";
    t.observe_step(&[call("browser_open", &args, page, true)]);
    assert!(t.take_note().is_none());
    t.observe_step(&[call("browser_open", &args, page, true)]);
    let note = t.take_note().expect("note at 2");
    assert!(note.contains("blocked"), "{note}");
    assert!(!t.force_wrapup());
    t.observe_step(&[call("browser_open", &args, page, true)]);
    assert!(t.force_wrapup(), "wrapup at 3");
}

#[test]
fn blocked_pages_on_different_hosts_do_not_accumulate() {
    let mut t = StreakTracker::new();
    let page = "⚠ [blocked] 网站拒绝了访问（access denied）。";
    for host in ["a.example", "b.example", "c.example"] {
        let args = json!({"url": format!("https://{host}/p")});
        t.observe_step(&[call("browser_open", &args, page, true)]);
    }
    assert!(t.take_note().is_none());
    assert!(!t.force_wrapup());
}

#[test]
fn structured_kind_tag_wins_over_heuristics() {
    assert_eq!(error_kind_of("ERROR: [denied] policy denied: blocked"), "denied");
    assert_eq!(error_kind_of("ERROR: [connector] Connection Failed"), "connector");
    // Untagged text still classifies by heuristic.
    assert_eq!(error_kind_of("ERROR: Connection Failed: reset"), "network");
}

#[test]
fn target_extraction() {
    assert_eq!(target_of("fetch_url", &json!({"url": "https://x.example:8443/a?b=1"})), "x.example");
    assert_eq!(target_of("fs_read", &json!({"path": "src/main.rs"})), "src/main.rs");
    assert_eq!(target_of("exec_command", &json!({"command": "curl -s https://x"})), "curl");
    assert_eq!(target_of("web_search", &json!({"query": "q"})), "web_search");
}

#[test]
fn transient_write_error_does_not_prompt_a_retry() {
    let mut t = StreakTracker::new();
    let args = json!({});
    for _ in 0..ERROR_STREAK_NOTE_AT {
        t.observe_step(&[call("publish", &args, "ERROR: [transient] unavailable", false)]);
    }
    assert!(t.take_note().unwrap().contains("Do not repeat"));
}
