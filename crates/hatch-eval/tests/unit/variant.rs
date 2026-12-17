use super::*;

#[test]
fn formerly_redacted_seed_has_a_safe_id_and_surface_provenance() {
    let template = crate::weblive::default_world_dir();
    let tmp = tempfile::tempdir().unwrap();
    generate(&template, tmp.path(), 17).unwrap();
    let world_dir = tmp.path().join("world");
    let world = WebWorld::load(&world_dir).unwrap();
    let prompt = &world.spec.tasks[0].prompt;
    assert!(fixture_markers(prompt)
        .iter()
        .any(|id| id.starts_with("WF-v")));
    assert_eq!(hatch_core::secrets::redact(prompt), prompt.as_str());
    let meta = Metadata::load(&world_dir).unwrap().unwrap();
    assert!(matches!(meta.variation_kind, Some(VariationKind::Surface)));
    assert!(meta.suite_checks.is_empty());
    for path in [
        tmp.path().join("variant.json"),
        world_dir.join(PROVENANCE_FILE),
    ] {
        let provenance: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(provenance["variation_kind"], "surface");
    }
}

#[test]
fn identical_seed_rebuilds_the_pack_and_new_seed_changes_the_evidence() {
    let template = crate::weblive::default_world_dir();
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let c = tmp.path().join("c");
    assert_eq!(
        generate(&template, &a, 42).unwrap(),
        generate(&template, &b, 42).unwrap()
    );
    assert_ne!(
        fingerprint(&a.join("world")).unwrap(),
        generate(&template, &c, 43).unwrap()
    );
    let page = "world/fixtures/requests.json";
    assert_ne!(
        std::fs::read(a.join(page)).unwrap(),
        std::fs::read(c.join(page)).unwrap()
    );
    assert!(markers_under(&a.join("world")).is_disjoint(&markers_under(&c.join("world"))));
}

#[test]
fn colliding_seeds_advance_past_the_template_version() {
    let template = crate::weblive::default_world_dir();
    let tmp = tempfile::tempdir().unwrap();
    let url = "https://pypi.org/pypi/requests/json";
    let pointer = "/info/version";
    let source = Truth::Fixture(Fixtures::load(&template.join("fixtures")).unwrap().into());
    let source_version = source.json_value(url, pointer).unwrap();
    for seed in [3157, 3297] {
        let output = tmp.path().join(seed.to_string());
        generate(&template, &output, seed).unwrap();
        let generated = Truth::Fixture(
            Fixtures::load(&output.join("world/fixtures"))
                .unwrap()
                .into(),
        );
        assert_ne!(generated.json_value(url, pointer).unwrap(), source_version);
    }
}
