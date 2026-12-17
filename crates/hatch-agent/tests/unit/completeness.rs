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
        effect_summary("cp", "{\"source\":\"a.txt\"}", false),
        effect_summary("cp", "{\"source\":\"b.txt\"}", true),
    ];
    let note = completeness_note("把 a.txt 和 b.txt 都拷过去", &effects);
    assert!(note.contains("把 a.txt 和 b.txt 都拷过去"));
    assert!(note.contains("cp({\"source\":\"a.txt\"})"));
    assert!(note.contains("cp({\"source\":\"b.txt\"}) (execution failed)"));
    assert!(note.contains("make the missing calls now"));
}

#[test]
fn long_input_is_clipped() {
    let long = "字".repeat(5000);
    let empty_note = completeness_note(&long, &[]);
    assert!(empty_note.chars().count() < 2200);
    assert!(empty_note.contains(&format!("{}…", "字".repeat(1500))));

    let effect = effect_summary("write_file", &long, true);
    let effects = vec![effect.clone(); MAX_RECORDED_EFFECTS];
    let full_note = completeness_note(&long, &effects);
    assert!(full_note.chars().count() <= 2400);
    assert!(full_note.contains(effect.as_str()));
    assert!(full_note.contains("More actions in tool history"));
    assert!(full_note.contains("Avoid repeating completed work"));
}
