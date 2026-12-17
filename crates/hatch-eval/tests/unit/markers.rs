use super::*;

#[test]
fn markers_are_emails_and_ticket_ids() {
    let m = fixture_markers("把HT-2291的修订稿发给 zhou.ning@corp.example。utf-8 与 v2 不算。");
    assert_eq!(
        m.into_iter().collect::<Vec<_>>(),
        vec!["HT-2291".to_string(), "zhou.ning@corp.example".to_string()]
    );
}

#[test]
fn fingerprint_changes_with_content_and_paths() {
    let a = tempfile::tempdir().unwrap();
    std::fs::write(a.path().join("x.txt"), "one").unwrap();
    let first = fingerprint(a.path()).unwrap();
    assert!(first.starts_with("v2:"));
    assert_eq!(fingerprint_version(&first), "v2");
    assert_eq!(fingerprint_version("deadbeef"), "v1");
    assert_eq!(first, fingerprint(a.path()).unwrap());
    std::fs::write(a.path().join("x.txt"), "two").unwrap();
    assert_ne!(first, fingerprint(a.path()).unwrap());
    std::fs::rename(a.path().join("x.txt"), a.path().join("y.txt")).unwrap();
    assert_ne!(first, fingerprint(a.path()).unwrap());
}

/// Shared with scripts/test_review_research_brief.py: both implementations
/// must produce this exact digest, binary content included.
#[test]
fn fingerprint_matches_the_cross_language_vector() {
    let a = tempfile::tempdir().unwrap();
    std::fs::create_dir(a.path().join("sub")).unwrap();
    std::fs::write(a.path().join("a.txt"), b"hello\n").unwrap();
    std::fs::write(a.path().join("sub/b.bin"), [0xff, 0x00, 0x80]).unwrap();
    assert_eq!(
        fingerprint(a.path()).unwrap(),
        "v2:5b82883acdd1ea6fa1a5bf0046f0804a20030856e32d1895bae18d1f966c1a77"
    );
}

#[test]
fn fingerprint_tracks_png_pdf_and_non_utf8_binary_changes() {
    let a = tempfile::tempdir().unwrap();
    let png = a.path().join("page.png");
    let pdf = a.path().join("doc.pdf");
    let raw = a.path().join("blob.bin");
    // PNG signature + non-UTF-8 bytes, PDF with binary comment header, arbitrary invalid UTF-8.
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\xff\xfe\x01").unwrap();
    std::fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n1 0 obj\n(page1)\nendobj\n").unwrap();
    std::fs::write(&raw, [0xff, 0xfe, 0x00, 0x80, 0x81]).unwrap();

    let base = fingerprint(a.path()).unwrap();

    std::fs::write(&png, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\xff\xfe\x02").unwrap();
    let after_png = fingerprint(a.path()).unwrap();
    assert_ne!(after_png, base);

    std::fs::write(&pdf, b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n1 0 obj\n(page2)\nendobj\n").unwrap();
    let after_pdf = fingerprint(a.path()).unwrap();
    assert_ne!(after_pdf, after_png);

    std::fs::write(&raw, [0xff, 0xfe, 0x00, 0x80, 0x82]).unwrap();
    let after_raw = fingerprint(a.path()).unwrap();
    assert_ne!(after_raw, after_pdf);
}

#[test]
fn fingerprint_errors_on_unreadable_or_missing_paths() {
    let missing = tempfile::tempdir().unwrap();
    let gone = missing.path().join("does-not-exist");
    assert!(fingerprint(&gone).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let a = tempfile::tempdir().unwrap();
        let file = a.path().join("secret.bin");
        std::fs::write(&file, [0xff, 0x00]).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let res = fingerprint(a.path());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        // Root can still read 0o000 files; only assert error for non-root.
        if unsafe { libc::geteuid() } != 0 {
            assert!(res.is_err());
        }
    }
}
