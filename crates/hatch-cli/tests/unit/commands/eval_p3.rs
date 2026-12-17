use super::*;
use crate::commands::eval_record::Recording;
use crate::commands::eval_repeat;

fn capabilities(abilities: &[u8]) -> Value {
    json!({
        "world": "doc-world",
        "domain": "office",
        "difficulty": ["multi-step"],
        "inputs": ["text"],
        "artifacts": ["answer"],
        "tasks": {"t1": [{"check": "pass", "abilities": abilities}]}
    })
}

fn write_world(world: &Path) {
    std::fs::create_dir_all(world.join("project")).unwrap();
    std::fs::write(world.join("expectations.json"), "{\"x\":1}").unwrap();
    std::fs::write(
        world.join("project/doc.pdf"),
        b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage-1-then-2\n",
    )
    .unwrap();
    write_atomic(&world.join("capabilities.json"), &capabilities(&[1])).unwrap();
}

/// Runs a two-round batch. `mutate` edits the source pack after round 1
/// has copied it, so round 2 must be voided before execution.
fn run_batch(world: &Path, out: &Path, id: &str, mutate: Option<&dyn Fn(&Path)>) {
    let parent = Recording {
        world,
        live: false,
        heldout: false,
        settings: json!({"repeat": 2}),
        round_origin: None,
        frozen: None,
    };
    let result = parent.run(out, id.into(), |_| {
        eval_repeat::run(&parent, id, out, 2, |_, dir| {
            hatch_eval::isolation::expect(&[])?;
            if let Some(mutate) = mutate {
                mutate(world);
            }
            write_atomic(
                &dir.unwrap().join("report.json"),
                &json!({"world": "doc-world", "checks": [{"name": "pass", "passed": true}]}),
            )
        })
    });
    match mutate {
        None => result.unwrap(),
        // Only the voided round may fail the batch, never metadata checks.
        Some(_) => {
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("1 轮评估中断或无法取证"), "{error}");
        }
    }
    let parent_run = read_json(&out.join("run.json")).unwrap();
    assert_eq!(parent_run["metadata"]["world"], "doc-world", "{parent_run}");
}

fn assert_round_two_voided(baseline: &Path, candidate: &Path) {
    let diff_out = candidate.parent().unwrap().join("compare.json");
    compare(baseline, candidate, Some(&diff_out)).unwrap();
    let report = read_json(&diff_out).unwrap();
    assert_eq!(report["counts"]["both_pass"], 1, "{report}");
    assert_eq!(report["counts"]["voided"], 1, "{report}");
    let r2 = &report["rounds"][1];
    assert_eq!(r2["round"], 2);
    assert_eq!(r2["candidate"]["status"], "invalid");
    assert_eq!(r2["candidate"]["invalid_reason"], "fixture_changed");
    let child = read_json(&candidate.join("round-2/run.json")).unwrap();
    let parent = read_json(&candidate.join("run.json")).unwrap();
    // The void child keeps its actual fingerprint as evidence, but records
    // the batch's frozen rules.
    assert_eq!(r2["candidate"]["fixture_fingerprint"], child["fixture_fingerprint"]);
    assert_ne!(child["fixture_fingerprint"], parent["fixture_fingerprint"]);
    assert_eq!(child["metadata"], parent["metadata"]);
}

#[test]
fn compare_keeps_valid_rounds_when_a_child_is_voided_for_fixture_changed() {
    let temp = tempfile::tempdir().unwrap();
    let world = temp.path().join("world");
    write_world(&world);
    let baseline = temp.path().join("baseline");
    let candidate = temp.path().join("candidate");

    run_batch(&world, &baseline, "base-parent", None);
    run_batch(&world, &candidate, "cand-parent", Some(&|world: &Path| {
        std::fs::write(
            world.join("project/doc.pdf"),
            b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage-2-then-1\n",
        )
        .unwrap();
    }));
    assert_round_two_voided(&baseline, &candidate);

    // Removing isolation.json breaks verification of the fixture_changed exception.
    std::fs::remove_file(candidate.join("round-2/isolation.json")).unwrap();
    assert!(compare(&baseline, &candidate, None).is_err());
}

#[test]
fn compare_still_rejects_unverified_or_normal_child_fingerprint_mismatch() {
    let temp = tempfile::tempdir().unwrap();
    let world = temp.path().join("world");
    write_world(&world);
    let baseline = temp.path().join("baseline");
    let candidate = temp.path().join("candidate");

    run_batch(&world, &baseline, "base-parent", None);
    run_batch(&world, &candidate, "cand-parent", None);

    // Mutating a normal completed child's fingerprint must still fail.
    let r2_path = candidate.join("round-2/run.json");
    let mut r2 = read_json(&r2_path).unwrap();
    r2["fixture_fingerprint"] = json!("v2:tampered");
    write_atomic(&r2_path, &r2).unwrap();
    assert!(compare(&baseline, &candidate, None).is_err());

    // Mixing v1 and v2 top-level fingerprints fails with a version mismatch message.
    let base_path = baseline.join("run.json");
    let mut base = read_json(&base_path).unwrap();
    base["fixture_fingerprint"] = json!("legacyhexwithoutprefix");
    write_atomic(&base_path, &base).unwrap();
    let err = compare(&baseline, &candidate, None).unwrap_err().to_string();
    assert!(err.contains("指纹算法"), "{err}");
}

#[test]
fn editing_capability_metadata_mid_batch_voids_only_that_round() {
    let temp = tempfile::tempdir().unwrap();
    let world = temp.path().join("world");
    write_world(&world);
    let baseline = temp.path().join("baseline");
    let candidate = temp.path().join("candidate");

    run_batch(&world, &baseline, "base-parent", None);
    run_batch(&world, &candidate, "cand-parent", Some(&|world: &Path| {
        // Re-attribute the check to another ability between rounds.
        write_atomic(&world.join("capabilities.json"), &capabilities(&[2])).unwrap();
    }));
    assert_round_two_voided(&baseline, &candidate);
    let parent = read_json(&candidate.join("run.json")).unwrap();
    assert_eq!(parent["metadata"]["tasks"]["t1"][0]["abilities"], json!([1]));
}
