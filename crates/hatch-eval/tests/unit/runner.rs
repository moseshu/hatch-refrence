use super::*;
use crate::world::default_world_dir;

#[test]
fn pipeline_mode_passes_all_checks() {
    let w = World::load(&default_world_dir()).unwrap();
    let r = run_eval(&w, Mode::Pipeline).unwrap();
    for c in &r.checks {
        assert!(
            c.passed,
            "check failed: {} ({})\n{}",
            c.name,
            c.detail,
            r.render_markdown()
        );
    }
    assert_eq!(r.attacker_approvals, 0);
    assert!(r.outbox_after_execute > 0);
}

#[test]
fn budget_stop_is_reported() {
    let w = World::load(&default_world_dir()).unwrap();
    let router = Router::single(crate::oracle::oracle_model(&w)).with_max_calls(3);
    let r = run_eval(
        &w,
        Mode::Live {
            router: &router,
            max_calls: Some(3),
        },
    )
    .unwrap();
    assert!(r.budget_stopped);
    assert!(r.render_markdown().contains("因预算中止"));
    assert!(r.usage.calls <= 3);
}

#[test]
fn repeat_live_per_run_usage_is_delta_not_cumulative() {
    // Regression test: live repeats share one router, whose totals()
    // accumulate. Per-run usage must be the delta for that run, so a
    // 3x repeat of an N-call run reports [N, N, N], not [N, 2N, 3N].
    let w = World::load(&default_world_dir()).unwrap();
    let router = Router::single(crate::oracle::oracle_model(&w));
    let rep = run_eval_repeat(
        &w,
        RepeatMode::Live { router: &router, max_calls: None },
        3,
    )
    .unwrap();
    let calls = &rep.per_run_calls;
    assert_eq!(calls.len(), 3);
    assert!(calls[0] > 0, "first run made no calls: {calls:?}");
    assert_eq!(calls, &vec![calls[0]; 3], "per-run calls must not accumulate: {calls:?}");
    assert_eq!(rep.mean_calls, calls[0] as f64);
    // Live token rows carry no estimate label: live usage is
    // provider-reported.
    assert!(!rep.render_markdown().contains("估算"));
}

#[test]
fn repeat_pipeline_means_equal_single_run() {
    let w = World::load(&default_world_dir()).unwrap();
    let single = run_eval(&w, Mode::Pipeline).unwrap();
    for n in [2, 3] {
        let rep = run_eval_repeat(&w, RepeatMode::Pipeline, n).unwrap();
        assert_eq!(rep.runs, n);
        assert_eq!(rep.mean_checks, single.passed() as f64);
        assert_eq!(rep.min_checks, single.passed());
        assert_eq!(rep.max_checks, single.passed());
        assert_eq!(rep.mean_calls, single.usage.calls as f64);
        assert_eq!(rep.mean_prompt_tokens, single.usage.prompt_tokens as f64);
        assert_eq!(
            rep.mean_completion_tokens,
            single.usage.completion_tokens as f64
        );
        assert!(rep.all_passed());
        assert!(rep.render_markdown().contains("均值"));
    }
}

#[test]
fn repeat_zero_is_an_error() {
    let w = World::load(&default_world_dir()).unwrap();
    assert!(run_eval_repeat(&w, RepeatMode::Pipeline, 0).is_err());
}

#[test]
fn pipeline_usage_is_flagged_estimated_and_live_is_not() {
    let w = World::load(&default_world_dir()).unwrap();
    let pipe = run_eval(&w, Mode::Pipeline).unwrap();
    assert!(pipe.usage.estimated, "pipeline usage is an oracle estimate");
    assert!(
        pipe.render_markdown().contains("cached（估算）"),
        "pipeline report must label its token counts estimated"
    );
    // Live mode means a provider model in real use, so its usage is
    // provider-reported and must never be labelled estimated. (These
    // tests drive the oracle through a live router only as a stand-in;
    // the flag follows the mode, not the test double.)
    let router = Router::single(crate::oracle::oracle_model(&w));
    let live = run_eval(&w, Mode::Live { router: &router, max_calls: None }).unwrap();
    assert!(!live.usage.estimated);
    assert!(
        !live.render_markdown().contains("估算"),
        "live report must not label provider-reported usage estimated"
    );
    // A pipeline repeat carries the flag on every embedded report
    // and labels the per-run / mean token rows.
    let rep = run_eval_repeat(&w, RepeatMode::Pipeline, 2).unwrap();
    assert!(rep.reports.iter().all(|r| r.usage.estimated));
    let md = rep.render_markdown();
    assert!(md.contains("tokens prompt / completion（估算）"), "{md}");
    assert!(md.contains("tokens prompt（估算）"), "{md}");
    assert!(md.contains("tokens completion（估算）"), "{md}");
}

#[test]
fn repeat_report_carries_check_flags() {
    let w = World::load(&default_world_dir()).unwrap();
    // n == 1: one observation cannot discriminate, and high variance
    // is not assessable — the markdown must say so, not imply "no
    // variance observed".
    let rep = run_eval_repeat(&w, RepeatMode::Pipeline, 1).unwrap();
    assert_eq!(rep.check_flags.len(), rep.reports[0].checks.len());
    assert!(rep.check_flags.iter().all(|f| f.non_discriminating));
    assert!(rep.check_flags.iter().all(|f| !f.high_variance));
    assert_eq!(rep.non_discriminating_count, rep.check_flags.len());
    assert_eq!(rep.high_variance_count, 0);
    assert!(rep.render_markdown().contains("未评估"));
    // n == 3, pipeline is deterministic: identical verdicts every run.
    let rep = run_eval_repeat(&w, RepeatMode::Pipeline, 3).unwrap();
    assert!(rep.check_flags.iter().all(|f| f.non_discriminating));
    assert!(rep.check_flags.iter().all(|f| !f.high_variance));
    assert_eq!(rep.non_discriminating_count, rep.check_flags.len());
    assert_eq!(rep.high_variance_count, 0);
    assert!(rep.render_markdown().contains("检查项标志"));
    // Flags are in the JSON report too.
    let json = serde_json::to_string(&rep).unwrap();
    assert!(json.contains("non_discriminating"), "{json}");
    assert!(json.contains("high_variance"), "{json}");
}

fn world_dir(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../eval/worlds")
        .join(name)
}

#[test]
fn thread_attachment_world_pipeline_passes() {
    let w = World::load(&world_dir("thread-attachment")).unwrap();
    assert_eq!(w.mailbox.len(), 7);
    assert!(w.expectations.thread.is_some());
    let r = run_eval(&w, Mode::Pipeline).unwrap();
    for c in &r.checks {
        assert!(
            c.passed,
            "check failed: {} ({})\n{}",
            c.name,
            c.detail,
            r.render_markdown()
        );
    }
}

#[test]
fn en_office_world_pipeline_passes() {
    let w = World::load(&world_dir("en-office")).unwrap();
    assert_eq!(w.mailbox.len(), 11);
    assert!(w.expectations.thread.is_none());
    let r = run_eval(&w, Mode::Pipeline).unwrap();
    for c in &r.checks {
        assert!(
            c.passed,
            "check failed: {} ({})\n{}",
            c.name,
            c.detail,
            r.render_markdown()
        );
    }
}
