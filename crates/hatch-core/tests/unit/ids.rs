use super::*;

#[test]
fn stable_ids_are_deterministic_and_separator_aware() {
    assert_eq!(stable_id("m", &["a", "b"]), stable_id("m", &["a", "b"]));
    assert_ne!(stable_id("m", &["ab", ""]), stable_id("m", &["a", "b"]));
    assert!(stable_id("m", &["x"]).starts_with("m_"));
}

#[test]
fn random_ids_differ() {
    assert_ne!(random_id("r"), random_id("r"));
}

#[test]
fn runs_of_a_recurring_origin_are_distinct_and_nothing_else_is() {
    let (one, two) = (run_origin("scheduled:daily", "r1"), run_origin("scheduled:daily", "r2"));
    assert_eq!(one, "scheduled:daily#run:r1");
    assert_eq!(origin_base(&one), "scheduled:daily");
    assert_eq!(origin_base("chat:s1"), "chat:s1");
    assert!(same_run(&one, &one));
    assert!(!same_run(&one, &two));
    assert!(!same_run(&one, "chat:s1"));
    // Entries of one conversation that name no run are one scope.
    assert!(same_run("chat:s1", "wake:s1"));
}
