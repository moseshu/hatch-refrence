use super::*;

#[test]
fn a_pack_without_a_persona_has_no_email_exemption() {
    let checkout = tempfile::tempdir().unwrap();
    let worlds = checkout.path().join("eval/worlds");
    std::fs::create_dir_all(&worlds).unwrap();
    std::fs::write(worlds.join("public.txt"), "sam@example.invalid RC-3594").unwrap();
    let pack = tempfile::tempdir().unwrap();
    std::fs::write(
        pack.path().join("private.txt"),
        "SAM@example.invalid rc-3594",
    )
    .unwrap();

    let problems = source_problems(pack.path(), &worlds, None).join(" ");
    assert!(problems.contains("2 个标识"));
    assert!(!problems.contains("example.invalid"));
    let problems = source_problems(pack.path(), &worlds, Some("sam@example.invalid")).join(" ");
    assert!(problems.contains("1 个标识"));
}
