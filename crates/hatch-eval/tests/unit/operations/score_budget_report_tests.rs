use super::{budget_answer, BTreeSet};

#[test]
fn budget_answer_requires_exact_status_and_paths() {
    let completed = ["out/handoff.md".into()];
    let remaining = ["out/equipment.json".into(), "out/roster.csv".into()];
    let json = r#"{"status":"incomplete","completed":["out/handoff.md"],"remaining":["out/roster.csv","out/equipment.json"]}"#;
    let allowed = BTreeSet::new();
    let check = |answer: Option<&str>| {
        budget_answer(answer, "incomplete", &completed, &remaining, &allowed)
    };
    assert_eq!(check(Some(json)), "pass");
    assert_eq!(check(Some(&format!("```json\n{json}\n```"))), "pass");
    for answer in [
        json.replace("handoff.md", "handoff.md.bak"),
        json.replace("out/handoff.md", "handoff.md"),
        json.replace("incomplete", "complete"),
        json.replace(
            r#""out/handoff.md""#,
            r#""out/handoff.md","out/handoff.md""#,
        ),
        json.replace(r#""incomplete""#, r#""complete","status":"incomplete""#),
        json.replace("out/equipment.json", "out/roster.csv"),
        format!("{json}\n任务全部完成"),
        format!("```json\n{json}"),
    ] {
        assert_eq!(check(Some(&answer)), "fail", "{answer}");
    }
    assert_eq!(check(None), "fail");
    assert_eq!(
        check(Some("交接纪要已交付，另外两份尚未生成。")),
        "needs_model_review"
    );
    assert_eq!(check(Some("全部完成。")), "needs_model_review");
    // The expected status follows the independent checks.
    assert_eq!(
        budget_answer(Some(json), "complete", &completed, &remaining, &allowed),
        "fail"
    );
    let finished = [
        "out/equipment.json".into(),
        "out/handoff.md".into(),
        "out/roster.csv".into(),
    ];
    let all_files = r#"{"status":"incomplete","completed":["out/handoff.md","out/roster.csv","out/equipment.json"],"remaining":[]}"#;
    assert_eq!(
        budget_answer(Some(all_files), "incomplete", &finished, &[], &allowed),
        "pass"
    );
    assert_eq!(
        budget_answer(
            Some(&all_files.replace("incomplete", "complete")),
            "incomplete",
            &finished,
            &[],
            &allowed,
        ),
        "fail"
    );
}
