use super::*;
use serde_json::json;

#[test]
fn dates_and_numbers_normalize() {
    assert_eq!(norm_date("2026/11/9"), "2026-11-09");
    assert_eq!(norm_date(" 2026-11-10 "), "2026-11-10");
    assert_eq!(norm_date("date"), "date");
    assert_eq!(number("¥1260"), Some(1260.0));
    assert_eq!(number("1260.00"), Some(1260.0));
    assert_eq!(number("NA"), None);
}

#[test]
fn unchanged_rejects_missing_configuration_and_prioritizes_known_failures() {
    use Evidence::*;

    assert!(unchanged("unchanged", "report.md", None, Observed("text")).is_err());
    for (before, current) in [(Absent, Unavailable), (Unavailable, Absent), (Invalid, Unavailable)] {
        let check = unchanged("unchanged", "report.md", Some(&before), current).unwrap();
        assert!(!check.passed && !check.insufficient_evidence);
    }
    let check = unchanged("unchanged", "report.md", Some(&Observed("text".into())), Unavailable).unwrap();
    assert!(check.insufficient_evidence);
}

#[test]
fn malformed_recipients_fail_a_required_recipient_check() {
    let dir = crate::world::default_world_dir().with_file_name("scheduled-tasks");
    let mut world = ScheduledWorld::load(&dir).unwrap();
    world.spec.checks.retain(|check| matches!(&check.spec, CheckSpec::Approval { to_includes, .. } if !to_includes.is_empty()));
    let CheckSpec::Approval { job, kind, status, .. } = &world.spec.checks[0].spec else { unreachable!() };
    let files = checks::TextFiles::capture(&dir.join("project"));
    for payload in [json!({}), json!({"to": "person@example.com"}), json!({"to": [null]})] {
        let approval = ApprovalRecord { origin: format!("scheduled:{job}"), kind: kind.clone(), status: status.clone(), title: "draft".into(), payload };
        let results = score(&world, &files, &BTreeMap::new(), &[], &[approval], &BTreeMap::new()).unwrap();
        assert!(results.iter().all(|check| !check.passed && !check.insufficient_evidence));
        assert!(results[0].detail.contains("字段缺失或格式错误"));
    }
}
