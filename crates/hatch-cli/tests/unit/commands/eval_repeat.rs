use super::*;

#[test]
fn a_leak_voids_only_its_own_round() {
    let temp = tempfile::tempdir().unwrap();
    let world = temp.path().join("world");
    let out = temp.path().join("out");
    std::fs::create_dir(&world).unwrap();
    std::fs::write(world.join("expectations.json"), "{}").unwrap();
    let parent = Recording {
        world: &world, live: false, heldout: false,
        settings: json!({"repeat":2}), round_origin: None, frozen: None,
    };
    let seen = std::cell::RefCell::new(std::collections::BTreeSet::new());
    let result = parent.run(&out, "parent".into(), |_| {
        run(&parent, "parent", &out, 2, |snapshot, dir| {
            let envelope = read_json(&snapshot.join("expectations.json"))?;
            let marker = envelope["canary"].as_str().unwrap().to_owned();
            assert!(seen.borrow_mut().insert(marker.clone()));
            hatch_eval::isolation::expect(&[])?;
            if seen.borrow().len() == 1 {
                std::thread::spawn(move || {
                    hatch_core::audit::observe("tool.result", &marker);
                }).join().unwrap();
            }
            write_atomic(&dir.unwrap().join("report.json"),
                &json!({"world":"world","checks":[{"name":"pass","passed":true}]}))
        })
    });
    assert!(result.is_err());
    let aggregate = read_json(&out.join("run.json")).unwrap();
    assert_eq!(aggregate["rounds"].as_array().unwrap().len(), 1);
    let invalid = read_json(&out.join("round-1/run.json")).unwrap();
    assert_eq!(invalid["invalid_reason"], "canary_leak");
    assert_eq!(invalid["checks_total"], 0);
    let ok = read_json(&out.join("round-2/run.json")).unwrap();
    assert_eq!(ok["status"], "completed");
    assert_eq!(ok["checks_passed"], 1);
    assert_eq!(ok["fixture_fingerprint"], invalid["fixture_fingerprint"]);
}

#[test]
fn a_pack_edited_mid_batch_is_never_merged() {
    let temp = tempfile::tempdir().unwrap();
    let world = temp.path().join("world");
    let out = temp.path().join("out");
    std::fs::create_dir(&world).unwrap();
    std::fs::write(world.join("expectations.json"), "{\"x\":1}").unwrap();
    let parent = Recording {
        world: &world, live: false, heldout: false,
        settings: json!({"repeat":2}), round_origin: None, frozen: None,
    };
    let result = parent.run(&out, "parent".into(), |_| {
        run(&parent, "parent", &out, 2, |_, dir| {
            hatch_eval::isolation::expect(&[])?;
            // Edit the source after the first round has copied it.
            std::fs::write(world.join("expectations.json"), "{\"x\":2}").unwrap();
            write_atomic(&dir.unwrap().join("report.json"),
                &json!({"world":"world","checks":[{"name":"pass","passed":true}]}))
        })
    });
    assert!(result.is_err());
    let frozen = read_json(&out.join("run.json")).unwrap()["fixture_fingerprint"].clone();
    let first = read_json(&out.join("round-1/run.json")).unwrap();
    assert_eq!(first["status"], "completed");
    assert_eq!(first["fixture_fingerprint"], frozen);
    let second = read_json(&out.join("round-2/run.json")).unwrap();
    assert_eq!(second["status"], "invalid");
    assert_eq!(second["invalid_reason"], "fixture_changed");
    assert_ne!(second["fixture_fingerprint"], frozen);
    assert!(!out.join("round-2/report.json").exists());
    let aggregate = read_json(&out.join("report.json")).unwrap();
    assert_eq!(aggregate["recorded_rounds"].as_array().unwrap().len(), 1);
}

#[test]
fn a_binary_asset_edited_mid_batch_voids_the_affected_round() {
    let temp = tempfile::tempdir().unwrap();
    let world = temp.path().join("world");
    let out = temp.path().join("out");
    std::fs::create_dir_all(world.join("project")).unwrap();
    std::fs::write(world.join("expectations.json"), "{\"x\":1}").unwrap();
    let pdf = world.join("project/document.pdf");
    std::fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage1-page2\n").unwrap();
    let parent = Recording {
        world: &world, live: false, heldout: false,
        settings: json!({"repeat":2}), round_origin: None, frozen: None,
    };
    let result = parent.run(&out, "parent".into(), |_| {
        run(&parent, "parent", &out, 2, |_, dir| {
            hatch_eval::isolation::expect(&[])?;
            // Swap PDF bytes after round 1 copied the original fixture.
            std::fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage2-page1\n").unwrap();
            write_atomic(&dir.unwrap().join("report.json"),
                &json!({"world":"world","checks":[{"name":"pass","passed":true}]}))
        })
    });
    assert!(result.is_err());
    let frozen = read_json(&out.join("run.json")).unwrap()["fixture_fingerprint"].clone();
    assert!(frozen.as_str().unwrap().starts_with("v2:"));
    let first = read_json(&out.join("round-1/run.json")).unwrap();
    assert_eq!(first["status"], "completed");
    assert_eq!(first["fixture_fingerprint"], frozen);
    let second = read_json(&out.join("round-2/run.json")).unwrap();
    assert_eq!(second["status"], "invalid");
    assert_eq!(second["invalid_reason"], "fixture_changed");
    assert_ne!(second["fixture_fingerprint"], frozen);
    assert_eq!(second["provider_usage"]["calls"], 0);
    assert!(!out.join("round-2/report.json").exists());
    let aggregate = read_json(&out.join("report.json")).unwrap();
    assert_eq!(aggregate["recorded_rounds"].as_array().unwrap().len(), 1);
}
