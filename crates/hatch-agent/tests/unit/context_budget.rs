use super::*;

#[test]
fn trigger_boundary_is_strict() {
    // prefix + history == budget does not trigger; one token over does.
    assert!(!should_compact(600, 400, 1000));
    assert!(should_compact(600, 401, 1000));
    assert_eq!(history_threshold(1000, 600), 400);
}

#[test]
fn unknown_window_falls_back_to_total_only() {
    assert_eq!(effective_budget(64_000, None, 0.25), 64_000);
}

#[test]
fn small_window_is_ruled_by_the_ratio() {
    // 8k window × 0.25 = 2k binds before the 64k total.
    assert_eq!(effective_budget(64_000, Some(8_000), 0.25), 2_000);
    // 1M window × 0.25 = 250k: the total rules.
    assert_eq!(effective_budget(64_000, Some(1_000_000), 0.25), 64_000);
}

#[test]
fn prefix_over_budget_compacts_at_once() {
    assert_eq!(history_threshold(1000, 1500), 0);
    assert!(should_compact(1500, 1, 1000));
    // …and the cooldown never blocks a zero threshold.
    assert!(cooldown_passed(0, 0));
}

#[test]
fn cooldown_needs_half_the_threshold_of_new_history() {
    assert!(!cooldown_passed(499, 1000));
    assert!(cooldown_passed(500, 1000), "exactly half passes");
    assert!(cooldown_passed(1000, 1000));
}

#[test]
fn out_of_range_ratio_falls_back_to_default() {
    // 0 or >1 is a config error (validated at load); the pure
    // function must not produce a degenerate 0 budget from it.
    assert_eq!(effective_budget(64_000, Some(8_000), 0.0), 2_000);
    assert_eq!(effective_budget(64_000, Some(8_000), 2.0), 2_000);
}
