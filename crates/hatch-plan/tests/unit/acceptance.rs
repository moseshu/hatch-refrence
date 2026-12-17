use super::*;
use crate::plan::{PlanStep, RiskLevel, StepStatus};
use serde_json::json;

fn step(id: &str) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: id.into(),
        tool: "stub".into(),
        arguments: json!({}),
        files: vec![],
        expected: "ok".into(),
        risk: RiskLevel::Low,
        status: StepStatus::Pending,
        output: String::new(),
        approval_id: None,
    }
}

fn time_pred() -> AcceptanceItem {
    AcceptanceItem::Predicate {
        id: "cal-mail-time".into(),
        left: FieldRef {
            step: "s1".into(),
            field: "event.starts_at".into(),
        },
        op: PredicateOp::Equals,
        right: Some(Operand::Field {
            step: "s2".into(),
            field: "mail.meeting_time".into(),
        }),
        normalize: Some("rfc3339_tz".into()),
    }
}

fn bundle(event_start: &str, mail_time: Option<&str>) -> EvidenceBundle {
    let mut b = EvidenceBundle::new();
    let mut ev = StepEvidence::default();
    ev.fields
        .insert("event.starts_at".into(), json!(event_start));
    b.insert("s1".into(), ev);
    let mut mail = StepEvidence::default();
    if let Some(t) = mail_time {
        mail.fields.insert("mail.meeting_time".into(), json!(t));
    }
    b.insert("s2".into(), mail);
    b
}

#[test]
fn three_way_time_comparison() {
    let item = time_pred();
    // Consistent (same instant, different offset spelling) → Pass.
    let b = bundle("2026-11-22T10:00:00+08:00", Some("2026-11-22T02:00:00Z"));
    assert_eq!(evaluate(&item, &b, false).verdict, Verdict::Pass);
    // Each side observed but contradictory → Fail.
    let b = bundle("2026-11-22T10:00:00+08:00", Some("2026-11-22T11:00:00+08:00"));
    assert_eq!(evaluate(&item, &b, false).verdict, Verdict::Fail);
    // Mail time unconfirmable (absent) → Ambiguous.
    let b = bundle("2026-11-22T10:00:00+08:00", None);
    assert_eq!(evaluate(&item, &b, false).verdict, Verdict::Ambiguous);
}

#[test]
fn validate_rejects_bad_references() {
    let steps = vec![step("s1"), step("s2")];
    assert!(validate(&[time_pred()], &steps).is_ok());
    let bad_step = AcceptanceItem::Predicate {
        id: "x".into(),
        left: FieldRef {
            step: "nope".into(),
            field: "event.starts_at".into(),
        },
        op: PredicateOp::Exists,
        right: None,
        normalize: None,
    };
    assert!(validate(&[bad_step], &steps).is_err());
    let bad_field = AcceptanceItem::Predicate {
        id: "x".into(),
        left: FieldRef {
            step: "s1".into(),
            field: "event.bogus".into(),
        },
        op: PredicateOp::Exists,
        right: None,
        normalize: None,
    };
    assert!(validate(&[bad_field], &steps).is_err());
    let bad_op = AcceptanceItem::Predicate {
        id: "x".into(),
        left: FieldRef {
            step: "s1".into(),
            field: "event.title".into(),
        },
        op: PredicateOp::CountAtLeast,
        right: Some(Operand::Literal { value: json!(1) }),
        normalize: None,
    };
    assert!(validate(&[bad_op], &steps).is_err());
}

#[test]
fn exists_and_count_semantics() {
    let exists = AcceptanceItem::Predicate {
        id: "body".into(),
        left: FieldRef {
            step: "s2".into(),
            field: "mail.body".into(),
        },
        op: PredicateOp::Exists,
        right: None,
        normalize: None,
    };
    let mut b = EvidenceBundle::new();
    let mut mail = StepEvidence::default();
    mail.fields.insert("mail.body".into(), json!(""));
    b.insert("s2".into(), mail);
    assert_eq!(evaluate(&exists, &b, false).verdict, Verdict::Fail);
    let count = AcceptanceItem::Predicate {
        id: "to".into(),
        left: FieldRef {
            step: "s2".into(),
            field: "mail.to".into(),
        },
        op: PredicateOp::CountAtLeast,
        right: Some(Operand::Literal { value: json!(2) }),
        normalize: None,
    };
    let mut mail = StepEvidence::default();
    mail.fields
        .insert("mail.to".into(), json!(["a@x.com", "b@x.com"]));
    b.insert("s2".into(), mail);
    assert_eq!(evaluate(&count, &b, false).verdict, Verdict::Pass);
}

fn nl(id: &str) -> AcceptanceItem {
    AcceptanceItem::Nl {
        id: id.into(),
        expected: "邀请邮件写明会议时间".into(),
    }
}

#[test]
fn nl_checks_require_cited_bundle_evidence() {
    let items = vec![nl("nl-1")];
    let ids: HashSet<String> = ["s2".to_string()].into_iter().collect();
    let pass = |evidence: Vec<String>| NlItemVerdict {
        id: "nl-1".into(),
        verdict: Verdict::Pass,
        evidence,
        reason: "正文写明 10:00".into(),
    };
    let ok = nl_checks(&items, &[pass(vec!["s2".into()])], &ids, "d", false);
    assert_eq!(ok[0].verdict, Verdict::Pass);
    assert_eq!(ok[0].layer, Layer::L3);
    assert!(!ok[0].enforced);
    assert_eq!(ok[0].observed_digest, "d");
    // Pass without evidence, or citing evidence outside the
    // bundle, degrades to Ambiguous — never a free pass.
    let no_ev = nl_checks(&items, &[pass(vec![])], &ids, "d", false);
    assert_eq!(no_ev[0].verdict, Verdict::Ambiguous);
    let bad_ev = nl_checks(&items, &[pass(vec!["s9".into()])], &ids, "d", false);
    assert_eq!(bad_ev[0].verdict, Verdict::Ambiguous);
    let missing = nl_checks(&items, &[], &ids, "d", false);
    assert_eq!(missing[0].verdict, Verdict::Ambiguous);
}

#[test]
fn l3_reuse_needs_same_digest_and_item_set() {
    use crate::verification::{VerificationMode, VerificationReport};
    let items = vec![nl("nl-1")];
    let ids: HashSet<String> = ["s2".to_string()].into_iter().collect();
    let checks = nl_checks(
        &items,
        &[NlItemVerdict {
            id: "nl-1".into(),
            verdict: Verdict::Pass,
            evidence: vec!["s2".into()],
            reason: "ok".into(),
        }],
        &ids,
        "digest-a",
        false,
    );
    let report = VerificationReport {
        owner: "p".into(),
        version: 1,
        step_id: "@task-completion".into(),
        contract_digest: "c".into(),
        rules_digest: "r".into(),
        mode: VerificationMode::Enforce,
        attempt: 1,
        observed_at: "2026-11-22T00:00:00Z".into(),
        verdict: Verdict::Pass,
        shadow_verdict: Some(Verdict::Pass),
        checks,
    };
    let nl_ids: HashSet<String> = ["nl-1".to_string()].into_iter().collect();
    let reused = reusable_l3_checks(std::slice::from_ref(&report), "digest-a", &nl_ids)
        .expect("同摘要同条目应复用");
    assert_eq!(reused[0].verdict, Verdict::Pass);
    assert!(
        reusable_l3_checks(std::slice::from_ref(&report), "digest-b", &nl_ids).is_none(),
        "证据变了不得复用旧裁决"
    );
    let other: HashSet<String> = ["nl-2".to_string()].into_iter().collect();
    assert!(reusable_l3_checks(&[report], "digest-a", &other).is_none());
}

#[test]
fn enforce_parse_is_strict() {
    // Unset = shipped default: L2 gates, L3 observes.
    assert_eq!(
        AcceptanceEnforce::parse(None).unwrap(),
        AcceptanceEnforce { l2: true, l3: false }
    );
    assert_eq!(
        AcceptanceEnforce::shipped_default(),
        AcceptanceEnforce { l2: true, l3: false }
    );
    // Explicit rollback to all-Observe.
    assert_eq!(
        AcceptanceEnforce::parse(Some("none")).unwrap(),
        AcceptanceEnforce::default()
    );
    assert_eq!(
        AcceptanceEnforce::parse(Some("")).unwrap(),
        AcceptanceEnforce::default()
    );
    // An explicit list is exact: naming only l3 turns L2 off.
    assert_eq!(
        AcceptanceEnforce::parse(Some("l3")).unwrap(),
        AcceptanceEnforce { l2: false, l3: true }
    );
    assert_eq!(
        AcceptanceEnforce::parse(Some("l2")).unwrap(),
        AcceptanceEnforce { l2: true, l3: false }
    );
    assert_eq!(
        AcceptanceEnforce::parse(Some(" l2, l3 ")).unwrap(),
        AcceptanceEnforce { l2: true, l3: true }
    );
    assert!(AcceptanceEnforce::parse(Some("l1")).is_err());
    assert!(AcceptanceEnforce::parse(Some("all")).is_err());
    assert!(AcceptanceEnforce::parse(Some("none,l2")).is_err());
}

#[test]
fn file_fields_and_number_predicates() {
    let steps = vec![step("s1")];
    let size = AcceptanceItem::Predicate {
        id: "size".into(),
        left: FieldRef {
            step: "s1".into(),
            field: "file.bytes".into(),
        },
        op: PredicateOp::Equals,
        right: Some(Operand::Literal { value: json!(12) }),
        normalize: None,
    };
    assert!(validate(std::slice::from_ref(&size), &steps).is_ok());
    let bad = AcceptanceItem::Predicate {
        id: "size".into(),
        left: FieldRef {
            step: "s1".into(),
            field: "file.bytes".into(),
        },
        op: PredicateOp::Equals,
        right: Some(Operand::Literal {
            value: json!("12"),
        }),
        normalize: None,
    };
    assert!(validate(&[bad], &steps).is_err(), "数字字段不接受字符串字面量");
    let mut b = EvidenceBundle::new();
    let mut ev = StepEvidence::default();
    ev.fields.insert("file.bytes".into(), json!(12));
    ev.fields
        .insert("file.content".into(), json!("项目评审会纪要"));
    b.insert("s1".into(), ev);
    assert_eq!(evaluate(&size, &b, false).verdict, Verdict::Pass);
}
