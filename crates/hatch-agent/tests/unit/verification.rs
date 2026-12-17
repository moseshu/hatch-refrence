use super::{
    bound_prior_readbacks, clip_head_tail, fresh_prior_readbacks, eligible_readbacks,
    fit_prior_readbacks,
    format_pending_approvals, share_char_budget, summarize_output, AcceptanceItem,
    EARLY_PRIOR_READBACKS, MAX_PRIOR_READBACKS, MAX_PRIOR_READ_CHARS,
    MAX_PRIOR_READ_TOTAL_CHARS, MIN_CLIPPED_PRIOR_READ_CHARS,
};
use crate::independent_grader::{GraderEvidence, PRE_WRITE_READ_PREFIX};
use hatch_policy::{ActionClass, Approval, ApprovalStatus};
use std::time::{Duration, Instant};

fn sample_approval(
    id: &str,
    kind: &str,
    title: &str,
    preview: &str,
    status: ApprovalStatus,
) -> Approval {
    let now = hatch_core::time::now();
    Approval {
        id: id.into(),
        idempotency_key: format!("key-{id}"),
        kind: kind.into(),
        class: ActionClass::BrowserSubmit,
        title: title.into(),
        preview: preview.into(),
        payload: serde_json::json!({}),
        payload_hash: String::new(),
        reasons: Vec::new(),
        status,
        origin: "chat:s".into(),
        turn_id: "turn_1".into(),
        created_at: now,
        expires_at: now,
        decided_at: None,
        note: String::new(),
    }
}

#[test]
fn pending_approval_report_includes_concrete_action_id_status_and_excludes_preview() {
    let a1 = sample_approval(
        "apr_submit_1",
        "browser_click",
        "浏览器提交：「正式提交报名」 token=sk-secret1234567890abcdef1234567890",
        "PRIVATE_PREVIEW_BODY_AND_FORM_VALUE",
        ApprovalStatus::Pending,
    );
    let msg = format_pending_approvals(&[&a1]);
    assert!(msg.contains("已有 1 项动作等待审批或执行"), "{msg}");
    assert!(msg.contains("浏览器提交：「正式提交报名」"), "{msg}");
    assert!(msg.contains("browser_click"), "{msg}");
    assert!(msg.contains("apr_submit_1"), "{msg}");
    assert!(msg.contains("待审批，尚未执行"), "{msg}");
    assert!(msg.contains("批准前不会自动执行"), "{msg}");
    assert!(!msg.contains("sk-secret1234567890abcdef1234567890"), "{msg}");
    assert!(!msg.contains("PRIVATE_PREVIEW_BODY_AND_FORM_VALUE"), "{msg}");

    let a2 = sample_approval(
        "apr_exec_2",
        "write_file",
        "",
        "PRIVATE_FILE_CONTENT",
        ApprovalStatus::Approved,
    );
    let approved_msg = format_pending_approvals(&[&a2]);
    assert!(approved_msg.contains("write_file"), "{approved_msg}");
    assert!(approved_msg.contains("apr_exec_2"), "{approved_msg}");
    assert!(approved_msg.contains("已批准，等待执行"), "{approved_msg}");
    assert!(
        approved_msg.contains("已批准的动作尚未执行完成"),
        "{approved_msg}"
    );
    assert!(!approved_msg.contains("动作标题："), "{approved_msg}");
    assert!(!approved_msg.contains("PRIVATE_FILE_CONTENT"), "{approved_msg}");
}

#[test]
fn expired_or_already_graded_observations_cannot_trigger_a_grade() {
    let now = Instant::now();
    let old = now - Duration::from_secs(hatch_plan::verification::MAX_EVIDENCE_AGE_SECS as u64 + 1);
    let read = |id: &str| GraderEvidence {
        id: id.into(),
        source: "snapshot".into(),
        after_effect_count: Some(1),
        value: serde_json::json!("ok"),
    };
    let reads = [(old, read("read-1")), (now, read("read-2"))];
    assert!(eligible_readbacks(&reads[..1], 0).is_empty());
    assert!(eligible_readbacks(&reads, 2).is_empty());
    let fresh = eligible_readbacks(&reads, 1);
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].id, "read-2");
}

#[test]
fn prior_readbacks_drop_expired_and_bound_the_middle() {
    let now = Instant::now();
    let old = now - Duration::from_secs(hatch_plan::verification::MAX_EVIDENCE_AGE_SECS as u64 + 1);
    let mut reads = vec![(
        old,
        GraderEvidence {
            id: "pre-read-0".into(),
            source: format!("{PRE_WRITE_READ_PREFIX}read_calendar"),
            after_effect_count: Some(0),
            value: serde_json::json!("stale"),
        },
    )];
    for i in 1..=8 {
        reads.push((
            now,
            GraderEvidence {
                id: format!("pre-read-{i}"),
                source: format!("{PRE_WRITE_READ_PREFIX}read_calendar"),
                after_effect_count: Some(0),
                value: serde_json::json!(format!("baseline-{i}")),
            },
        ));
    }
    let kept = eligible_prior_readbacks(&reads);
    assert_eq!(kept.len(), 8, "expired dropped, all fresh kept");
    assert_eq!(kept[0].id, "pre-read-1");
    assert_eq!(kept[0].value, "baseline-1");
    assert_eq!(kept[7].id, "pre-read-8");
    assert_eq!(kept[7].value, "baseline-8");

    for i in 9..=MAX_PRIOR_READBACKS + 2 {
        reads.push((
            now,
            GraderEvidence {
                id: format!("pre-read-{i}"),
                source: format!("{PRE_WRITE_READ_PREFIX}read_calendar"),
                after_effect_count: Some(0),
                value: serde_json::json!(format!("baseline-{i}")),
            },
        ));
    }
    let kept = eligible_prior_readbacks(&reads);
    assert_eq!(kept.len(), MAX_PRIOR_READBACKS);
    // Past the bound the middle of the run goes: the earliest reads
    // (where constraint sources usually are) and the latest both stay.
    let values: Vec<_> = kept.iter().map(|o| o.value.as_str().unwrap().to_string()).collect();
    assert_eq!(values[0], "baseline-1");
    assert_eq!(values[EARLY_PRIOR_READBACKS - 1], format!("baseline-{EARLY_PRIOR_READBACKS}"));
    assert_eq!(values[EARLY_PRIOR_READBACKS], format!("baseline-{}", EARLY_PRIOR_READBACKS + 3));
    assert_eq!(values[MAX_PRIOR_READBACKS - 1], format!("baseline-{}", MAX_PRIOR_READBACKS + 2));
    assert_eq!(kept[MAX_PRIOR_READBACKS - 1].id, format!("pre-read-{MAX_PRIOR_READBACKS}"));
}

const RULE: &str = "Policy page. Orders to zone North ship only on route K3; other routes do not serve North.";

fn pre_read(source: &str, text: String) -> GraderEvidence {
    GraderEvidence {
        id: "pre-read-0".into(),
        source: format!("{PRE_WRITE_READ_PREFIX}{source}"),
        after_effect_count: Some(0),
        value: serde_json::json!(text),
    }
}

fn long_page(label: &str) -> String {
    format!("Title: {label}\nBody:\n{}", "Item details and controls. ".repeat(200))
}

/// An early constraint source (a policy page) must survive later page
/// views and form echoes, past the count bound too, and readbacks
/// demoted by a later write share the same bound and budget.
#[test]
fn early_constraint_read_survives_later_reads_and_shares_the_budget() {
    let mut observations = vec![pre_read("browser_open", long_page("home")), pre_read("browser_open", RULE.into())];
    for i in 0..MAX_PRIOR_READBACKS + 6 {
        observations.push(pre_read("browser_open", long_page(&format!("item-{i}"))));
    }
    observations.push(pre_read("browser_select", "Selected \"2\" (not submitted yet)".into()));
    // Demoted readbacks arrive raw (never summarized) and last.
    observations.push(pre_read("browser_read", "Receipt view. ".repeat(4000)));

    let kept = bound_prior_readbacks(observations);
    assert_eq!(kept.len(), MAX_PRIOR_READBACKS);
    let texts: Vec<&str> = kept.iter().map(|o| o.value.as_str().unwrap()).collect();
    assert_eq!(texts[1], RULE, "policy read kept whole");
    assert!(texts[MAX_PRIOR_READBACKS - 1].starts_with("Receipt view."), "latest demoted read kept");
    let total: usize = texts.iter().map(|t| t.chars().count()).sum();
    assert!(total <= MAX_PRIOR_READ_TOTAL_CHARS, "{total}");
    assert!(texts.iter().all(|t| t.chars().count() <= MAX_PRIOR_READ_CHARS));
    for (index, obs) in kept.iter().enumerate() {
        assert_eq!(obs.id, format!("pre-read-{}", index + 1));
    }
}

/// Under the 128KB payload limit, reads shrink together rather than
/// the oldest being dropped; required evidence is never cut.
#[test]
fn payload_pressure_shrinks_reads_instead_of_dropping_early_ones() {
    let items = vec![AcceptanceItem::Nl { id: "final-answer".into(), expected: "check the answer".into() }];
    let required = vec![GraderEvidence {
        id: "exec-1".into(),
        source: crate::independent_grader::EXECUTION_RECORD_SOURCE.into(),
        after_effect_count: None,
        value: serde_json::json!("x".repeat(crate::independent_grader::MAX_PAYLOAD_BYTES - 14_000)),
    }];
    let mut prior = vec![pre_read("browser_open", RULE.into())];
    for i in 0..10 {
        prior.push(pre_read("browser_open", format!("{}{}", long_page(&format!("item-{i}")), "y".repeat(2048))));
    }
    let fitted = fit_prior_readbacks(prior.clone(), "goal", &items, &required, "answer");
    let mut combined = fitted.clone();
    combined.extend(required.iter().cloned());
    let rubric = vec![crate::independent_grader::RubricItem { id: "final-answer".into(), expected: "check the answer".into() }];
    let bytes = crate::independent_grader::payload_text("goal", &rubric, &combined, "answer").len();
    assert!(bytes <= crate::independent_grader::MAX_PAYLOAD_BYTES, "{bytes}");
    assert_eq!(fitted.len(), prior.len(), "every read kept, clipped");
    assert_eq!(fitted[0].value, RULE, "short early read kept whole");
    assert!(fitted[1..].iter().all(|o| {
        let n = o.value.as_str().unwrap().chars().count();
        (MIN_CLIPPED_PRIOR_READ_CHARS..5000).contains(&n)
    }));

    // With almost no room, reads are dropped from the middle: the early
    // policy read and the latest read stay, each at least the floor.
    let tight = vec![GraderEvidence {
        value: serde_json::json!("x".repeat(crate::independent_grader::MAX_PAYLOAD_BYTES - 1_500)),
        ..required[0].clone()
    }];
    let fitted = fit_prior_readbacks(prior, "goal", &items, &tight, "answer");
    assert!((2..11).contains(&fitted.len()), "{}", fitted.len());
    assert_eq!(fitted[0].value, RULE);
    assert!(fitted.last().unwrap().value.as_str().unwrap().contains("item-9"));
    assert!(fitted[1..]
        .iter()
        .all(|o| o.value.as_str().unwrap().chars().count() >= MIN_CLIPPED_PRIOR_READ_CHARS));
    for (index, obs) in fitted.iter().enumerate() {
        assert_eq!(obs.id, format!("pre-read-{}", index + 1));
    }
}

/// A clipped text is exactly the requested length: the kept body is
/// sized by the marker's real length (its digit count varies), so a
/// caller's minimum such as the 256-character floor always holds.
#[test]
fn clip_head_tail_hits_the_requested_length_exactly() {
    for total in [257, 300, 999, 1000, 1001, 1026, 1027, 10_025, 10_027, 100_041] {
        let text: String = "ab".repeat(total).chars().take(total).collect();
        for max in [28, 40, 120, MIN_CLIPPED_PRIOR_READ_CHARS, 1000, 2048] {
            let clipped = clip_head_tail(&text, max);
            let expected = total.min(max);
            assert_eq!(clipped.chars().count(), expected, "total={total} max={max}");
        }
    }
    let utf8 = format!("开始{}结束", "测".repeat(3000));
    let clipped = clip_head_tail(&utf8, MIN_CLIPPED_PRIOR_READ_CHARS);
    assert_eq!(clipped.chars().count(), MIN_CLIPPED_PRIOR_READ_CHARS);
    assert!(clipped.starts_with("开始") && clipped.ends_with("结束"));
}

/// Many long reads with little payload room (24 reads, about 8KB left):
/// every read the grader still sees keeps at least the floor.
#[test]
fn payload_pressure_never_clips_a_read_below_the_floor() {
    let items = vec![AcceptanceItem::Nl { id: "final-answer".into(), expected: "check the answer".into() }];
    let prior: Vec<_> = (0..MAX_PRIOR_READBACKS)
        .map(|i| pre_read("browser_open", long_page(&format!("item-{i}"))))
        .collect();
    for room in [4_000, 8_200, 9_000, 12_000] {
        let required = vec![GraderEvidence {
            id: "exec-1".into(),
            source: crate::independent_grader::EXECUTION_RECORD_SOURCE.into(),
            after_effect_count: None,
            value: serde_json::json!("x".repeat(crate::independent_grader::MAX_PAYLOAD_BYTES - room)),
        }];
        let fitted = fit_prior_readbacks(prior.clone(), "goal", &items, &required, "answer");
        assert!(!fitted.is_empty(), "room={room}");
        let shortest = fitted
            .iter()
            .map(|o| o.value.as_str().unwrap().chars().count())
            .min()
            .unwrap();
        assert!(shortest >= MIN_CLIPPED_PRIOR_READ_CHARS, "room={room} shortest={shortest}");
        assert!(fitted[0].value.as_str().unwrap().contains("item-0"), "earliest read kept");
        assert!(fitted.last().unwrap().value.as_str().unwrap().contains(&format!("item-{}", MAX_PRIOR_READBACKS - 1)));
    }
}

#[test]
fn char_budget_gives_short_items_full_text_and_splits_the_rest() {
    assert_eq!(share_char_budget(&[10, 5000, 5000], 1000, 2048), vec![10, 495, 495]);
    assert_eq!(share_char_budget(&[100, 200], 1000, 2048), vec![100, 200]);
    assert_eq!(share_char_budget(&[5000, 5000], 100_000, 2048), vec![2048, 2048]);
    assert_eq!(share_char_budget(&[], 1000, 2048), Vec::<usize>::new());
    for n in 1..=MAX_PRIOR_READBACKS {
        let caps = share_char_budget(&vec![9999; n], MAX_PRIOR_READ_TOTAL_CHARS, MAX_PRIOR_READ_CHARS);
        assert!(caps.iter().sum::<usize>() <= MAX_PRIOR_READ_TOTAL_CHARS);
        assert!(caps.iter().all(|&c| c >= MAX_PRIOR_READ_TOTAL_CHARS / MAX_PRIOR_READBACKS));
    }
}

#[test]
fn summarize_output_preserves_json_status_and_id_fields() {
    let huge = "x".repeat(4000);
    let raw = serde_json::json!({
        "blob": huge,
        "nested": {"items": vec!["a"; 400]},
        "status": "ok",
        "event_id": "evt_42",
        "receipt": "rcpt_999"
    })
    .to_string();
    let summary = summarize_output(&raw, 300);
    assert!(summary.chars().count() <= 300, "{summary}");
    let parsed: serde_json::Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["event_id"], "evt_42");
    assert_eq!(parsed["receipt"], "rcpt_999");
}

#[test]
fn summarize_output_preserves_utf8_head_and_tail() {
    let raw = format!("开始：{}，结束回执：成功编号42", "测".repeat(500));
    let summary = summarize_output(&raw, 120);
    assert!(summary.chars().count() <= 120, "{summary}");
    assert!(summary.starts_with("开始："));
    assert!(summary.ends_with("成功编号42"));
    assert!(summary.contains("[truncated"));
}

fn eligible_prior_readbacks(
    reads: &[(std::time::Instant, crate::independent_grader::GraderEvidence)],
) -> Vec<crate::independent_grader::GraderEvidence> {
    bound_prior_readbacks(fresh_prior_readbacks(reads))
}
