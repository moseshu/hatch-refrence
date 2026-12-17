use super::*;
use chrono::Duration;
use hatch_core::time::now;
use hatch_core::Trust;

fn claim(salience: f64, last_used: Option<Timestamp>, created: Timestamp) -> Claim {
    Claim {
        id: "clm_x".into(),
        subject: "user".into(),
        text: "x".into(),
        tags: vec![],
        source: "user:chat".into(),
        trust: Trust::User,
        confidence: 0.9,
        created_at: created,
        valid_until: None,
        supersedes: None,
        replaced_by: None,
        inferred: false,
        salience,
        last_used_at: last_used,
    }
}

#[test]
fn decay_halves_each_half_life_and_floors() {
    let now = now();
    let cfg = RankingConfig::default();
    let c = claim(0.5, Some(now), now);
    assert!((decay_factor(&c, &now, cfg) - 1.0).abs() < 1e-9);
    let c = claim(0.5, Some(now - Duration::days(90)), now);
    assert!((decay_factor(&c, &now, cfg) - 0.5).abs() < 1e-9);
    let c = claim(0.5, Some(now - Duration::days(180)), now);
    assert!((decay_factor(&c, &now, cfg) - 0.25).abs() < 1e-9);
    let c = claim(0.5, Some(now - Duration::days(900)), now);
    assert!((decay_factor(&c, &now, cfg) - 0.05).abs() < 1e-9, "floored");
}

#[test]
fn null_last_used_falls_back_to_created_at() {
    let now = now();
    let cfg = RankingConfig::default();
    let fresh = claim(0.5, None, now);
    assert!((decay_factor(&fresh, &now, cfg) - 1.0).abs() < 1e-9);
    let old = claim(0.5, None, now - Duration::days(180));
    assert!((decay_factor(&old, &now, cfg) - 0.25).abs() < 1e-9);
}

#[test]
fn salience_scales_score_and_zero_never_surfaces() {
    let now = now();
    let cfg = RankingConfig::default();
    let hi = claim(0.9, Some(now), now);
    let lo = claim(0.3, Some(now), now);
    assert!((combined_score(2.0, &hi, &now, cfg) - 1.8).abs() < 1e-9);
    assert!((combined_score(2.0, &lo, &now, cfg) - 0.6).abs() < 1e-9);
    let zero = claim(0.0, Some(now), now);
    assert_eq!(combined_score(2.0, &zero, &now, cfg), 0.0);
}

#[test]
fn combined_never_exceeds_raw_bm25() {
    let now = now();
    let cfg = RankingConfig::default();
    let c = claim(0.9, Some(now - Duration::days(30)), now);
    assert!(combined_score(3.0, &c, &now, cfg) <= 3.0);
}
