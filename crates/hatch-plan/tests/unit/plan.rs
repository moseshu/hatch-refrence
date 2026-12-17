use super::*;

#[test]
fn status_roundtrip_and_terminal() {
    for s in [
        PlanStatus::Draft,
        PlanStatus::Blocked,
        PlanStatus::Failed,
        PlanStatus::NeedsReapproval,
        PlanStatus::Completed,
    ] {
        assert_eq!(PlanStatus::parse(s.as_str()).unwrap(), s);
    }
    assert!(PlanStatus::Completed.is_terminal());
    assert!(PlanStatus::Failed.is_terminal());
    assert!(!PlanStatus::Blocked.is_terminal());
    assert!(!PlanStatus::Approved.is_terminal());
    assert!(PlanStatus::parse("bogus").is_err());
}

#[test]
fn milestone_json_roundtrip() {
    let ms = vec![
        Milestone::new("初稿"),
        Milestone {
            title: "终稿".into(),
            done: true,
        },
    ];
    let raw = Plan::milestones_json(&ms);
    assert_eq!(Plan::parse_milestones_json(&raw), ms);
    assert_eq!(Plan::milestones_json(&[]), "[]");
    assert!(Plan::parse_milestones_json("").is_empty());
    assert!(Plan::parse_milestones_json("not json").is_empty());
}
