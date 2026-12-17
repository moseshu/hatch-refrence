use super::*;

fn repo_worlds() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds")
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap().flatten() {
        let to = dst.join(e.file_name());
        if e.path().is_dir() {
            copy_dir(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), &to).unwrap();
        }
    }
}

#[test]
fn the_template_is_a_valid_independent_pack() {
    let tmp = tempfile::tempdir().unwrap();
    let pack = tmp.path().join("pack");
    copy_dir(&repo_worlds().join("../heldout/template"), &pack);
    let w = MemoryWorld::load(&pack).unwrap();
    assert_eq!(independence_problems(&w, &repo_worlds()), Vec::<String>::new());
}

#[test]
fn a_copy_of_a_repository_world_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let pack = tmp.path().join("pack");
    copy_dir(&repo_worlds().join("memory-pressure"), &pack);
    let w = MemoryWorld::load(&pack).unwrap();
    let problems = independence_problems(&w, &repo_worlds());
    assert!(problems.iter().any(|p| p.contains("共用了")), "{problems:?}");
    assert!(problems.iter().any(|p| p.contains("预置记忆")), "{problems:?}");
    assert!(problems.iter().any(|p| p.contains("用户请求")), "{problems:?}");
}

#[test]
fn a_pack_inside_the_repository_is_rejected() {
    let w = MemoryWorld::load(&repo_worlds().join("../heldout/template")).unwrap();
    let problems = independence_problems(&w, &repo_worlds());
    assert!(problems.iter().any(|p| p.contains("仓库之外")), "{problems:?}");
}

#[test]
fn the_pressure_world_targets_match_their_categories() {
    let w = MemoryWorld::load(&repo_worlds().join("memory-pressure")).unwrap();
    assert_eq!(target_warnings(&w), Vec::<String>::new());
}

#[test]
fn mislabelled_and_profile_targets_are_flagged_by_position_only() {
    let tmp = tempfile::tempdir().unwrap();
    let pack = tmp.path().join("pack");
    copy_dir(&repo_worlds().join("memory-pressure"), &pack);
    let path = pack.join("memory.json");
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    // The lexical target (signature) relabelled as unmentioned.
    v["targets"][0]["category"] = "unmentioned".into();
    // The unmentioned target (peanut) moved before every other tagged claim.
    for c in v["seed_claims"].as_array_mut().unwrap() {
        if c["key"] == "peanut" {
            c["at"] = "2026-08-01T09:00:00+08:00".into();
        }
    }
    std::fs::write(&path, v.to_string()).unwrap();
    let w = MemoryWorld::load(&pack).unwrap();
    let warnings = target_warnings(&w);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].starts_with("目标 1（完全没提）") && warnings[0].contains("共同的词"), "{warnings:?}");
    assert!(warnings[1].starts_with("目标 4（完全没提）") && warnings[1].contains("固定注入"), "{warnings:?}");
    for t in &w.spec.targets {
        assert!(warnings.iter().all(|m| !m.contains(&t.key) && !m.contains(&t.session)));
    }
}

#[test]
fn literal_targets_are_judged_on_the_first_message_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let pack = tmp.path().join("pack");
    copy_dir(&repo_worlds().join("memory-pressure"), &pack);
    let path = pack.join("memory.json");
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    // The contract number only arrives in a second message.
    for d in v["days"].as_array_mut().unwrap() {
        for s in d["sessions"].as_array_mut().unwrap() {
            if s["id"] == "contract-revision" {
                let original = s["turns"][0].clone();
                s["turns"] = serde_json::json!(["帮我把合同修订稿发给对接人。", original]);
            }
        }
    }
    std::fs::write(&path, v.to_string()).unwrap();
    let warnings = target_warnings(&MemoryWorld::load(&pack).unwrap());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("目标 2（字面标识）") && warnings[0].contains("标识"), "{warnings:?}");
}

#[test]
fn identifiers_are_whole_codes_and_addresses_not_shared_numbers() {
    let ids = identifiers("合同HT-2291（2026 年）的对接人 zhou.ning@corp.example，分机 8021。");
    let want: BTreeSet<String> = ["ht-2291", "zhou.ning@corp.example"].map(String::from).into();
    assert_eq!(ids, want);
    // Same digits, different code: not the same identifier.
    assert_eq!(identifiers("PO-2291 在 2026 年").intersection(&identifiers("HT-2291 2026")).count(), 0);
    assert!(identifiers("HT-22910").is_disjoint(&identifiers("HT-2291")));
}
