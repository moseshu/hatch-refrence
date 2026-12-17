use super::*;

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("project")).unwrap();
    fs::write(tmp.path().join("expectations.json"), "{ \"x\": 1 }\n").unwrap();
    fs::write(tmp.path().join("review-guide.md"), "guide").unwrap();
    tmp
}

#[test]
fn rejects_named_renamed_and_linked_grader_files() {
    let tmp = fixture();
    let root = tmp.path();
    let source = root.join("expectations.json");
    let copy = root.join("project/note");
    fs::copy(&source, &copy).unwrap();
    assert!(preflight(root).is_err());
    fs::remove_file(&copy).unwrap();
    std::os::unix::fs::symlink(&source, &copy).unwrap();
    assert!(preflight(root).is_err());
    fs::remove_file(&copy).unwrap();
    fs::hard_link(&source, &copy).unwrap();
    assert!(preflight(root).is_err());
    fs::remove_file(&copy).unwrap();
    fs::write(root.join("project/review-guide.md"), "other").unwrap();
    assert!(preflight(root).is_err());
    assert!(mounted(
        Path::new("/usr/share/eval"),
        &hatch_sandbox::helper::host_mounts().collect::<Vec<_>>()
    ));
}

#[test]
fn only_this_packs_scorer_names_and_nontrivial_copies_are_refused() {
    let tmp = fixture();
    let root = tmp.path();
    fs::create_dir_all(root.join("project/config")).unwrap();
    // Registered names this pack does not use are ordinary project files.
    fs::write(root.join("project/config/schedule.json"), "{\"jobs\":[]}").unwrap();
    fs::create_dir(root.join("project/oracle")).unwrap();
    fs::write(root.join("project/oracle/schema.sql"), "create table t (x int);").unwrap();
    preflight(root).unwrap();
    // Content-free scorer files do not collide with equally empty project files.
    fs::write(root.join("canaries.json"), " {}\n").unwrap();
    fs::write(root.join("project/empty.json"), "{}").unwrap();
    preflight(root).unwrap();
    // This pack's own names stay refused at any depth, as do real copies.
    fs::write(root.join("project/config/expectations.json"), "{}").unwrap();
    assert!(preflight(root).is_err());
    fs::remove_file(root.join("project/config/expectations.json")).unwrap();
    fs::write(root.join("project/config/notes.txt"), "guide").unwrap();
    assert!(preflight(root).is_err());
}

#[test]
fn an_unregistered_envelope_is_an_error_not_a_config() {
    let tmp = fixture();
    let iso = Isolation::prepare(tmp.path()).unwrap();
    let marked = iso.state.snapshot.join("expectations.json");
    // Outside the scope, e.g. on a worker thread, the envelope is not parsed.
    assert!(read_text(&marked).is_err());
    let elsewhere = tmp.path().join("project/copied.json");
    fs::copy(&marked, &elsewhere).unwrap();
    iso.scope(|_| assert!(read_text(&elsewhere).is_err()));
    assert_eq!(fs::read_to_string(tmp.path().join("expectations.json")).unwrap(), "{ \"x\": 1 }\n");
}

#[test]
fn missing_context_or_declaration_and_probe_mismatch_fail_closed() {
    assert!(required(None, false).unwrap().is_none());
    assert!(required(None, true).is_err());
    let tmp = fixture();
    let iso = Isolation::prepare(tmp.path()).unwrap();
    // No driver declared anything.
    assert!(iso.verify().is_err());
    assert_eq!(iso.report()["capabilities_declared"], serde_json::Value::Null);
    // Declared but never probed, as a runner building tools directly would.
    iso.scope(|_| expect(&[Need::Workspace]).unwrap());
    assert!(iso.verify().is_err());
    // Probed but undeclared is a gap too.
    let other = Isolation::prepare(tmp.path()).unwrap();
    other.scope(|dir| {
        expect(&[]).unwrap();
        let mut cfg = hatch_browser::BrowserConfig::new(dir);
        cfg.allow_loopback = true;
        cfg.local_site_port = Some(12345);
        browser(&hatch_browser::Broker::new(cfg), 12345).unwrap();
    });
    assert!(other.verify().is_err());
    other.scope(|_| expect(&[Need::Browser]).unwrap());
    other.verify().unwrap();
    assert_eq!(other.report()["capabilities_probed"], serde_json::json!(["browser"]));
}

#[test]
fn oracle_names_are_protected_and_fingerprint_matches_the_source() {
    let tmp = fixture();
    let root = tmp.path();
    fs::create_dir(root.join("oracle")).unwrap();
    fs::write(root.join("oracle/reference.txt"), "answer 42\n").unwrap();
    let before = crate::markers::fingerprint(root).unwrap();
    let iso = Isolation::prepare(root).unwrap();
    assert_eq!(iso.fingerprint(), before);
    // Same name with a trailing-newline difference: not a byte copy.
    fs::write(root.join("project/reference.txt"), "answer 42").unwrap();
    assert!(preflight(root).is_err());
    assert_ne!(crate::markers::fingerprint(root).unwrap(), before);
}

#[test]
fn binary_assets_change_both_source_and_isolated_copy_fingerprints() {
    let tmp = fixture();
    let root = tmp.path();
    let pdf = root.join("project/doc.pdf");
    let png = root.join("project/scan.png");
    fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage-1-then-2\n").unwrap();
    fs::write(&png, b"\x89PNG\r\n\x1a\n\xff\xfe\x01").unwrap();

    let before = crate::markers::fingerprint(root).unwrap();
    let iso1 = Isolation::prepare(root).unwrap();
    assert_eq!(iso1.fingerprint(), before);

    fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\npage-2-then-1\n").unwrap();
    let after_pdf = crate::markers::fingerprint(root).unwrap();
    let iso2 = Isolation::prepare(root).unwrap();
    assert_eq!(iso2.fingerprint(), after_pdf);
    assert_ne!(iso2.fingerprint(), iso1.fingerprint());

    fs::write(&png, b"\x89PNG\r\n\x1a\n\xff\xfe\x02").unwrap();
    let after_png = crate::markers::fingerprint(root).unwrap();
    let iso3 = Isolation::prepare(root).unwrap();
    assert_eq!(iso3.fingerprint(), after_png);
    assert_ne!(iso3.fingerprint(), iso2.fingerprint());
}

#[test]
fn scorer_reads_unchanged_bytes_but_tool_cannot_open_either_copy() {
    let tmp = fixture();
    let before = crate::markers::fingerprint(tmp.path()).unwrap();
    let first = Isolation::prepare(tmp.path()).unwrap();
    let other = Isolation::prepare(tmp.path()).unwrap();
    assert_ne!(first.state.prefix, other.state.prefix);
    first.scope(|dir| {
        assert_eq!(
            read_text(dir.join("expectations.json")).unwrap(),
            "{ \"x\": 1 }\n"
        );
        assert_eq!(read_text(dir.join("review-guide.md")).unwrap(), "guide");
        let mut args = vec![dir.join("project").display().to_string()];
        args.extend(first.state.paths.iter().map(|p| p.display().to_string()));
        probe_files(&args).unwrap();
        args[0] = dir.display().to_string();
        assert!(probe_files(&args).is_err());
        assert!(service(dir).is_err());
    });
    assert_eq!(first.report()["grader_reads"], 2);
    assert_eq!(first.report()["leak_channels"], serde_json::json!([]));
    assert_eq!(before, crate::markers::fingerprint(tmp.path()).unwrap());
}

#[test]
fn browser_must_deny_other_origins() {
    let tmp = fixture();
    let iso = Isolation::prepare(tmp.path()).unwrap();
    iso.scope(|_| {
        let mut cfg = hatch_browser::BrowserConfig::new(tmp.path());
        cfg.allow_loopback = true;
        assert!(browser(&hatch_browser::Broker::new(cfg.clone()), 12345).is_err());
        cfg.local_site_port = Some(12345);
        browser(&hatch_browser::Broker::new(cfg), 12345).unwrap();
    });
}

#[test]
fn web_service_cannot_serve_grader_files() {
    let tmp = fixture();
    let root = tmp.path().join("fixtures");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("pages.json"),
        r#"{"https://example.org":{"file":"../expectations.json"}}"#,
    )
    .unwrap();
    assert!(crate::weblive::net::Fixtures::load(&root).is_err());
}

#[test]
#[ignore = "requires a working namespace helper; run explicitly in the Linux VM"]
fn widened_mount_is_detected_by_actual_shell() {
    let tmp = fixture();
    let root = tmp.path().canonicalize().unwrap();
    let paths = [root.join("expectations.json"), root.join("review-guide.md")];
    let sb = Sandbox {
        mode: SandboxMode::Namespaces,
        helper: Some(hatch_sandbox::HelperCmd::locate().unwrap()),
        limits: Default::default(),
        max_output: 4096,
    };
    shell_probe(&sb, &root.join("project"), &paths).unwrap();
    assert!(matches!(
        shell_probe(&sb, &root, &paths),
        Err(Error::Denied(_))
    ));
}
