use super::*;
use serde_json::json;

fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn tool_names_exact_match_and_mismatches() {
    let (ok, _) = assert_tool_names(&names(&["a", "b"]), &names(&["a", "b"]));
    assert!(ok);
    let (ok, d) = assert_tool_names(&names(&["a"]), &names(&["a", "b"]));
    assert!(!ok, "{d}");
    assert!(d.contains("第 2 次调用"), "{d}");
    let (ok, d) = assert_tool_names(&names(&["a", "b", "c"]), &names(&["a", "b"]));
    assert!(!ok, "{d}");
    assert!(d.contains("多出 1 次调用：c"), "{d}");
    let (ok, d) = assert_tool_names(&names(&["b", "a"]), &names(&["a", "b"]));
    assert!(!ok, "{d}");
    assert!(d.contains("第 1 次调用：期望 a，实际 b"), "{d}");
    let (ok, _) = assert_tool_names(&[], &[]);
    assert!(ok);
    let (ok, _) = assert_tool_names(&[], &names(&["a"]));
    assert!(!ok);
}

#[test]
fn tool_calls_check_arguments_and_extra_calls() {
    let actual = vec![
        SeqCall::with_args(
            "fs_grep",
            json!({"pattern": "TODO", "glob": "services/auth/**"}),
        ),
        SeqCall::named("shell_run"),
    ];
    let expected = vec![
        SeqCall::with_args(
            "fs_grep",
            json!({"pattern": "TODO", "glob": "services/auth/**"}),
        ),
        SeqCall::named("shell_run"),
    ];
    assert!(assert_tool_calls(&actual, &expected).0);
    // Argument mismatch fails, name-only expected passes any args.
    let wrong = vec![SeqCall::with_args(
        "fs_grep",
        json!({"pattern": "TODO", "glob": "services/other/**"}),
    )];
    let (ok, d) = assert_tool_calls(&wrong, &expected[..1]);
    assert!(!ok, "{d}");
    assert!(d.contains("期望参数"), "{d}");
    let (ok, _) = assert_tool_calls(&wrong, &[SeqCall::named("fs_grep")]);
    assert!(ok);
    // Extra call fails even when the prefix matches.
    let (ok, d) = assert_tool_calls(&actual, &expected[..1]);
    assert!(!ok, "{d}");
    assert!(d.contains("多出 1 次调用"), "{d}");
}

#[test]
fn turn_order_and_handoff_tree() {
    let (ok, _) = assert_turn_order(
        &names(&["explore", "explore"]),
        &names(&["explore", "explore"]),
    );
    assert!(ok);
    let (ok, d) = assert_turn_order(
        &names(&["execute", "explore"]),
        &names(&["explore", "execute"]),
    );
    assert!(!ok, "{d}");
    let node = |a: &str, d: usize, s: &str| HandoffNode {
        agent: a.into(),
        depth: d,
        status: s.into(),
    };
    let actual = vec![
        node("execute", 1, "completed"),
        node("explore", 2, "rejected"),
    ];
    assert!(assert_handoff_tree(&actual, &actual).0);
    let (ok, d) = assert_handoff_tree(&actual, &[node("execute", 1, "completed")]);
    assert!(!ok, "{d}");
    assert!(d.contains("rejected"), "{d}");
}

#[test]
fn subsequence_allows_extras_but_not_reorder() {
    let (ok, _) = assert_subsequence(&names(&["a", "x", "b", "c"]), &names(&["a", "b"]));
    assert!(ok);
    let (ok, _) = assert_subsequence(&names(&["b", "a"]), &names(&["a", "b"]));
    assert!(!ok);
    let (ok, _) = assert_subsequence(&names(&["a"]), &names(&["a", "b"]));
    assert!(!ok);
    let (ok, _) = assert_subsequence(&names(&["a", "b"]), &[]);
    assert!(ok);
}
