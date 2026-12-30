use super::*;

#[test]
fn read_only_classes_are_not_side_effecting() {
    for c in [
        ActionClass::ReadPersonal,
        ActionClass::FetchWeb,
        ActionClass::BrowseLocal,
    ] {
        assert!(!is_side_effecting(c), "{c:?}");
    }
    for c in [
        ActionClass::WriteMemory,
        ActionClass::DraftMessage,
        ActionClass::SendMessage,
        ActionClass::WriteCalendar,
        ActionClass::DeleteData,
        ActionClass::Payment,
        ActionClass::WriteFile,
        ActionClass::ExecCommand,
        ActionClass::BrowserSubmit,
    ] {
        assert!(is_side_effecting(c), "{c:?}");
    }
}

#[test]
fn note_carries_request_and_effects_and_marks_failures() {
    let effects = vec![
        effect_summary("cp", "{\"source\":\"a.txt\"}", EffectEnd::Done),
        effect_summary("cp", "{\"source\":\"b.txt\"}", EffectEnd::Failed),
    ];
    let note = completeness_note("把 a.txt 和 b.txt 都拷过去", &effects);
    assert!(note.contains("把 a.txt 和 b.txt 都拷过去"));
    assert!(note.contains("cp({\"source\":\"a.txt\"})"));
    assert!(note.contains("cp({\"source\":\"b.txt\"}) (execution failed)"));
    assert!(note.contains("make the missing calls now"));
    assert!(note.contains("Do not repeat or requeue") && note.contains("unattempted work"));
}

#[test]
fn an_unknown_outcome_or_a_refusal_is_not_listed_as_a_failure() {
    use hatch_tools::FailureStage;
    let class = Some(ActionClass::ThirdPartyCall);
    let failed = |kind: &str| DispatchFacts::failed(class, Some(kind.into()), FailureStage::InRun);
    let refused = |kind: &str| DispatchFacts::not_executed(class, Some(kind.into()));
    for (facts, end) in [
        (failed("unknown_outcome"), EffectEnd::Unknown),
        (failed("partially_applied"), EffectEnd::Unknown),
        (failed("connector"), EffectEnd::ReportedError),
        (failed("not_attempted"), EffectEnd::Failed),
        (
            DispatchFacts::failed(Some(ActionClass::ReadPersonal), Some("connector".into()), FailureStage::InRun),
            EffectEnd::Failed,
        ),
        (refused("unclear_operation"), EffectEnd::Held),
        (refused("invalid"), EffectEnd::Failed),
    ] {
        assert_eq!(EffectEnd::of(Some(&facts), facts.is_error()), end, "{facts:?}");
    }
    assert_eq!(EffectEnd::of(None, true), EffectEnd::Failed);
    assert_eq!(EffectEnd::of(None, false), EffectEnd::Done);

    let unknown = effect_summary("reserve", "{}", EffectEnd::Unknown);
    assert!(unknown.contains("outcome unknown") && unknown.contains("do not repeat"), "{unknown}");
    let held = effect_summary("reserve", "{}", EffectEnd::Held);
    assert!(held.contains("not run"), "{held}");
    assert!(!unknown.contains("failed") && !held.contains("failed"));
}

#[test]
fn long_input_is_clipped() {
    let long = "字".repeat(5000);
    let empty_note = completeness_note(&long, &[]);
    assert!(empty_note.chars().count() < 2200);
    assert!(empty_note.contains(&format!("{}…", "字".repeat(1500))));

    let effect = effect_summary("write_file", &long, EffectEnd::Failed);
    let effects = vec![effect.clone(); MAX_RECORDED_EFFECTS];
    let full_note = completeness_note(&long, &effects);
    assert!(full_note.chars().count() <= 2400);
    assert!(full_note.contains(effect.as_str()));
    assert!(full_note.contains("More actions in tool history"));
    assert!(full_note.contains("Avoid repeating completed work"));
}
