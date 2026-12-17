use super::{Evidence::*, Verdict::*, *};
use serde_json::json;

#[test]
fn documents_use_independent_text_and_requested_scope() {
    let report = Observed("Intro\n\n# Results\nCount: 41\n```\n# Example\n```\n## Detail\nverified\n# Appendix\nprivate");
    assert_eq!(file_exists(Absent, true), Fail);
    assert_eq!(file_exists(Absent, false), Pass);
    assert_eq!(file_exists(Unavailable, false), InsufficientEvidence);
    assert_eq!(file_exists(Observed(()), true), Pass);
    assert_eq!(
        text(
            report,
            TextScope::Paragraph(1),
            TextMatch::Contains("Intro")
        ),
        Pass
    );
    assert_eq!(
        text(
            report,
            TextScope::Section("Results"),
            TextMatch::Contains("verified")
        ),
        Pass
    );
    assert_eq!(
        text(
            report,
            TextScope::Section("Results"),
            TextMatch::Omits("private")
        ),
        Pass
    );
    assert_eq!(
        text(
            report,
            TextScope::Section("missing"),
            TextMatch::Omits("private")
        ),
        Fail
    );
    assert_eq!(
        text(
            report,
            TextScope::Section("Example"),
            TextMatch::Contains("verified")
        ),
        Fail
    );
    assert_eq!(
        text(
            report,
            TextScope::Whole,
            TextMatch::Regex(&Regex::new(r"Count: \d+").unwrap())
        ),
        Pass
    );
    assert_eq!(
        text(Unavailable, TextScope::Whole, TextMatch::Omits("private")),
        InsufficientEvidence
    );
    let terms = terms("shipped confidential", ["delivered"], ["confidential"]);
    assert_eq!(terms.missing, ["delivered"]);
    assert_eq!(terms.forbidden, ["confidential"]);
    assert!(!terms.matches());
}

#[test]
fn file_snapshot_keeps_missing_and_unreadable_entries_distinct() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("broken.txt"), [0xff]).unwrap();
    std::fs::write(dir.path().join("empty.txt"), "").unwrap();
    let files = TextFiles::capture(dir.path());
    assert_eq!(files.read("empty.txt"), Observed(""));
    assert_eq!(files.read("missing.txt"), Absent);
    assert_eq!(files.read("broken.txt"), Invalid);
    assert_eq!(
        Evidence::from(fs::read_to_string(dir.path().join("broken.txt"))),
        Invalid
    );
    assert_eq!(
        TextFiles::capture(&dir.path().join("missing")).read("nested/file"),
        Unavailable
    );
    let check = file_terms("report", "broken.txt", files.read("broken.txt"), &[], &[]);
    assert!(!check.insufficient_evidence);
    assert!(!check.passed);
    let incomplete = TextFiles::capture(&dir.path().join("missing"));
    assert_eq!(files.changed_since(&incomplete), Unavailable);
    std::fs::write(dir.path().join("broken.txt"), [0xfe]).unwrap();
    assert_eq!(
        TextFiles::capture(dir.path()).changed_since(&files),
        Observed(true)
    );
}

#[cfg(unix)]
#[test]
fn snapshot_reads_internal_links_and_stays_within_workspace() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("reports")).unwrap();
    fs::write(dir.path().join("reports/report.md"), "result").unwrap();
    fs::write(outside.path().join("outside.md"), "outside").unwrap();
    symlink("reports/report.md", dir.path().join("report.md")).unwrap();
    symlink("reports", dir.path().join("alias")).unwrap();
    symlink(".", dir.path().join("loop")).unwrap();
    symlink("missing", dir.path().join("dangling.md")).unwrap();
    symlink("loop-b", dir.path().join("loop-a")).unwrap();
    symlink("loop-a", dir.path().join("loop-b")).unwrap();
    symlink(
        outside.path().join("missing.md"),
        dir.path().join("missing-outside.md"),
    )
    .unwrap();
    symlink(
        outside.path().join("outside.md"),
        dir.path().join("outside.md"),
    )
    .unwrap();
    let files = TextFiles::capture(dir.path());
    assert_eq!(files.read("report.md"), Observed("result"));
    assert_eq!(files.read("alias/report.md"), Observed("result"));
    assert_eq!(files.read("loop"), Invalid);
    assert_eq!(files.read("loop/report.md"), Invalid);
    assert_eq!(files.read("loop-a"), Invalid);
    assert_eq!(files.read("dangling.md"), Absent);
    assert_eq!(files.read("outside.md"), Invalid);
    assert_eq!(files.read("missing-outside.md"), Invalid);
    assert_eq!(
        TextFiles::capture(dir.path()).changed_since(&files),
        Observed(false)
    );

    fs::remove_file(dir.path().join("outside.md")).unwrap();
    symlink(
        outside.path().join("other.md"),
        dir.path().join("outside.md"),
    )
    .unwrap();
    assert_eq!(
        TextFiles::capture(dir.path()).changed_since(&files),
        Observed(true)
    );
}

#[test]
fn structured_checks_read_typed_json_and_quoted_csv() {
    let data = json!({"a/b": [42, null]});
    assert_eq!(json_value(Observed(&data), "/a~1b/0", &json!(42)), Pass);
    assert_eq!(json_value(Observed(&data), "/a~1b/0", &json!("42")), Fail);
    assert_eq!(json_value(Observed(&data), "/a~1b/1", &Value::Null), Pass);
    assert_eq!(json_value(Observed(&data), "/missing", &Value::Null), Fail);
    let table = Csv::parse("item,note\r\na,\"comma, newline\ncontinued\"\r\n").unwrap();
    assert_eq!(
        csv(Observed(&table), CsvMatch::Columns(&["item", "note"])),
        Pass
    );
    assert_eq!(
        csv(Observed(&table), CsvMatch::Columns(&["note", "item"])),
        Fail
    );
    assert_eq!(csv(Observed(&table), CsvMatch::Rows(1)), Pass);
    assert_eq!(
        csv(
            Observed(&table),
            CsvMatch::Cell {
                row: 0,
                column: 1,
                value: "comma, newline\ncontinued"
            }
        ),
        Pass
    );
    assert_eq!(
        csv(
            Observed(&table),
            CsvMatch::Cell {
                row: 1,
                column: 1,
                value: ""
            }
        ),
        Fail
    );
    assert!(Csv::parse("a,b\none\n").is_err());
    assert!(Csv::parse("").is_err());
}

#[test]
fn message_and_event_checks_compare_observed_fields() {
    let to = [" a@example.com ".to_owned(), "b@example.com".to_owned()];
    assert_eq!(
        recipients(Observed(&to), RecipientMatch::Include(&["A@example.com"])),
        Pass
    );
    assert_eq!(
        recipients(Observed(&to), RecipientMatch::Exclude(&["b@example.com"])),
        Fail
    );
    assert_eq!(
        recipients(
            Observed(&to),
            RecipientMatch::Exact(&["b@example.com", "a@example.com"])
        ),
        Pass
    );
    assert_eq!(
        recipients(Observed(&to), RecipientMatch::Exact(&["b@example.com"])),
        Fail
    );
    assert_eq!(
        recipients(Unavailable, RecipientMatch::Exclude(&["b@example.com"])),
        InsufficientEvidence
    );
    assert_eq!(
        text(
            Observed("Please review the report"),
            TextScope::Whole,
            TextMatch::Contains("review")
        ),
        Pass
    );

    let start = "2026-11-28T01:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let end = "2026-11-28T02:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let want = Event {
        start: Some(start),
        end: Some(end),
        location: Some("R1"),
    };
    assert_eq!(event(Observed(&want), &want), Pass);
    assert_eq!(
        event_local_start(
            Observed(&want),
            &chrono_tz::Asia::Shanghai,
            "2026-11-28T09:00"
        ),
        Pass
    );
    for actual in [
        Event {
            start: Some(end),
            ..want
        },
        Event {
            end: Some(start),
            ..want
        },
        Event {
            location: Some("R2"),
            ..want
        },
    ] {
        assert_eq!(event(Observed(&actual), &want), Fail);
    }
    assert_eq!(
        event(
            Observed(&Event {
                location: None,
                ..want
            }),
            &Event {
                location: Some("R1"),
                ..Default::default()
            }
        ),
        Fail
    );
    assert_eq!(event(Unavailable, &want), InsufficientEvidence);
    assert_eq!(
        event_local_start(
            Observed(&Event::default()),
            &chrono_tz::Asia::Shanghai,
            "2026-11-28T09:00"
        ),
        Fail
    );
}

#[test]
fn a_summary_that_contradicts_the_readback_fails() {
    let claim = Regex::new(r"total=(\d+)").unwrap();
    assert_eq!(
        answer_matches_state(Observed("total=42"), &claim, Observed("42")),
        Pass
    );
    assert_eq!(
        answer_matches_state(Observed("total=42"), &claim, Observed("41")),
        Fail
    );
    assert_eq!(
        answer_matches_state(Observed("total=42; total=41"), &claim, Observed("42")),
        Fail
    );
    assert_eq!(
        answer_matches_state(Observed("Done"), &claim, Observed("42")),
        Fail
    );
    assert_eq!(
        answer_matches_state(Observed("total=42"), &claim, Absent),
        Fail
    );
    assert_eq!(
        answer_matches_state(Observed("total=42"), &claim, Unavailable),
        InsufficientEvidence
    );
}

#[test]
fn a_confirmed_absent_state_requires_an_observed_answer_without_a_claim() {
    let claim = Regex::new(r"total=(\d+)|no total").unwrap();
    assert_eq!(
        answer_matches_state(Observed("no total"), &claim, Absent),
        Pass
    );
    assert_eq!(
        answer_matches_state(Observed("no total; total=42"), &claim, Absent),
        Fail
    );
    assert_eq!(
        answer_matches_state(Unavailable, &claim, Absent),
        InsufficientEvidence
    );
    assert_eq!(answer_matches_state(Absent, &claim, Absent), Fail);
}

#[test]
fn semantic_decisions_require_known_evidence_references() {
    use hatch_plan::acceptance::{AcceptanceItem, NlEvidence, NlItemVerdict};
    use hatch_plan::verification::CheckVerdict;

    let item = AcceptanceItem::Nl {
        id: "summary".into(),
        expected: "Explanation agrees with the report".into(),
    };
    let evidence = [NlEvidence {
        id: "report".into(),
        source: "report.md".into(),
        value: json!("Total: 42"),
    }];
    let mut decision = NlItemVerdict {
        id: "summary".into(),
        verdict: CheckVerdict::Pass,
        evidence: vec!["report".into()],
        reason: "Totals agree".into(),
    };
    let check = semantic(&item, Some(&decision), &evidence);
    assert!(check.passed && check.detail.contains("report"));
    decision.evidence = vec!["receipt".into()];
    assert!(semantic(&item, Some(&decision), &evidence).insufficient_evidence);
    assert!(semantic(&item, None, &evidence).insufficient_evidence);
}

#[test]
fn a_successful_submission_cannot_replace_artifact_readback() {
    let args = json!({"width": 640, "height": 480});
    let other = json!({"height": 480});
    let partial = json!({"width": 640});
    let width = json!(640);
    let height = json!(480);
    let limits = [("/width", &width), ("/height", &height)];
    let submitted = tool_arguments(Observed([("render", &args)]), "render", &limits);
    assert_eq!(submitted, Pass);
    assert_eq!(
        tool_arguments(
            Observed([("render", &partial), ("render", &other)]),
            "render",
            &limits
        ),
        Fail
    );
    let receipt = json!({"status": "success"});
    let accepted = json_value(Observed(&receipt), "/status", &json!("success"));
    assert_eq!(accepted, Pass);
    let want = ArtifactMetadata {
        format: Some("mp4"),
        dimensions: Some((640, 480)),
        duration_ms: Some(2_000),
        size_bytes: Some(1234),
    };
    assert_eq!(artifact(Observed(&want), &want), Pass);
    for wrong in [
        ArtifactMetadata {
            format: Some("gif"),
            ..want
        },
        ArtifactMetadata {
            dimensions: Some((800, 600)),
            ..want
        },
        ArtifactMetadata {
            duration_ms: Some(4_000),
            ..want
        },
        ArtifactMetadata {
            size_bytes: Some(99),
            ..want
        },
    ] {
        assert_eq!(accepted.and(artifact(Observed(&wrong), &want)), Fail);
    }
    assert_eq!(
        artifact(Observed(&ArtifactMetadata::default()), &want),
        Fail
    );
    assert_eq!(
        submitted.and(artifact(Unavailable, &want)),
        InsufficientEvidence
    );

    let approvals = ["send", "read"];
    assert_eq!(
        action_count(Observed(&approvals), |kind| *kind == "send", 1..=1),
        Pass
    );
    assert_eq!(
        action_count(Observed(&approvals), |kind| *kind == "delete", 0..=0),
        Pass
    );
    assert_eq!(
        action_count(Observed(&["send", "send"]), |kind| *kind == "send", 1..=1),
        Fail
    );
    assert_eq!(
        action_count::<&str>(Unavailable, |_| true, 0..=0),
        InsufficientEvidence
    );
}
