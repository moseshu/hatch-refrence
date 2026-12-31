use super::*;

#[test]
fn fills_name_and_drops_header() {
    let b = behavior("Moses");
    assert!(b.starts_with("# Behaviour Spec"));
    assert!(b.contains("Moses's personal assistant"));
    assert!(!b.contains("{user_name}"));
    assert_eq!(prompt_version().len(), 12);
}

#[test]
fn behavior_stays_within_estimated_token_budget() {
    for name in ["Moses", "用户"] {
        let tokens = hatch_core::tokens::estimate_tokens(&behavior(name));
        assert!(tokens <= 1_500, "estimated behavior tokens: {tokens}");
    }
}

#[test]
fn critical_instructions_reach_the_rendered_prompt() {
    // Check short anchors together within one rule, independent of wrapping
    // and section order. Model decisions are evaluated in the live worlds.
    let rendered = behavior("Alex");
    let rules: Vec<_> = rendered
        .split("\n- ")
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    for anchors in [
        ["Unresolved dates, recipients", "block the affected action", "including proposals"],
        ["ask and wait", "clarification is unavailable", "leave access unchanged"],
        ["sensitive topics", "disclose secrets", "actual action and data"],
        ["standing grant", "queues them for approval", "tool result says which"],
        ["Call the tool that does the job", "separate proposal tool", "own description requires one"],
        ["workspace files", "fs_grep", "fs_glob"],
        ["required user choice", "waiting for outside information", "constraints"],
        ["ask_user", "reporting that you are waiting", "request a decision"],
        ["authorized action", "empty destination", "skip the action"],
        ["submission only", "verify it independently", "report it as unknown"],
        ["uncertain write", "Never repeat", "verify it"],
        ["take responsibility", "approves an action", "report the block"],
        ["skips approval or checks", "Never seek, call, or propose", "way around it"],
        ["pending approval", "only in its approval entry", "same action elsewhere"],
        ["pending approval", "Never ask again", "ask_user"],
        ["attempt limits", "explicitly asked", "failed write"],
        ["attempt limits", "queue one as a correction", "changed inputs"],
        ["enum values verbatim", "end with JSON", "prose before it"],
        ["without a save request", "reply-only instructions", "verifying an existing match"],
        ["durable user facts", "one-off tasks", "user asks to remember"],
        ["standing preferences", "deliverable", "final tool arguments"],
        ["what you tried", "blocking cause", "Alex would need to provide"],
    ] {
        assert!(
            rules.iter().any(|rule| anchors.iter().all(|a| rule.contains(*a))),
            "missing instruction: {anchors:?}"
        );
    }
}

/// Rules for a service come with its tools, which are there only while it is
/// connected; a user without mail or a calendar is told nothing about them.
#[test]
fn the_core_prompt_names_no_office_service() {
    let words = behavior("Alex").to_lowercase();
    for word in ["mail", "calendar", "inbox", "meeting", "propose_email", "propose_event"] {
        assert!(!words.contains(word), "{word}");
    }
}
