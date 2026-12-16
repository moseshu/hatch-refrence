//! Distinctive identifiers in evaluation fixtures.
//!
//! One definition shared by the fixture-leak audit (no fixture data in
//! shipped code) and the held-out independence check (a held-out pack
//! must not reuse the repository worlds' data).

use regex::Regex;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::OnceLock;

fn patterns() -> &'static (Regex, Regex) {
    static P: OnceLock<(Regex, Regex)> = OnceLock::new();
    P.get_or_init(|| {
        (
            Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+").expect("static regex"),
            // ASCII word boundaries: an id glued to CJK text (`发给HT-2291`) still counts.
            Regex::new(r"(?-u:\b)(?:[A-Za-z]{2,}-\d{3,}|WF-v[0-9a-f]{6}-[0-9a-f]{6})(?-u:\b)")
                .expect("static regex"),
        )
    })
}

/// Email addresses and ticket-style ids (`AB-1234`) in `text`.
pub fn fixture_markers(text: &str) -> BTreeSet<String> {
    let (email, ident) = patterns();
    email
        .find_iter(text)
        .chain(ident.find_iter(text))
        .map(|m| m.as_str().to_string())
        .collect()
}

/// Every readable file under `dir`, recursively, as (relative path, text),
/// sorted by path.
pub fn text_files(dir: &Path) -> Vec<(String, String)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, String)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, base, out);
            } else if let Ok(t) = std::fs::read_to_string(&p) {
                let rel = p.strip_prefix(base).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                out.push((rel, t));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Markers in every text file under `dir`.
pub fn markers_under(dir: &Path) -> BTreeSet<String> {
    text_files(dir).iter().flat_map(|(_, t)| fixture_markers(t)).collect()
}

/// Algorithm version for [`fingerprint`]. Prefixed onto every digest so runs
/// hashed under the legacy UTF-8-only algorithm (`"v1"`, unprefixed) are not
/// mistaken for fixture edits when compared against `"v2"` (all regular files,
/// raw bytes).
pub const FINGERPRINT_VERSION: &str = "v2";

/// Algorithm version of a stored fixture fingerprint (`"v2"` for `"v2:..."`,
/// `"v1"` for legacy unprefixed hex digests).
pub fn fingerprint_version(fingerprint: &str) -> &str {
    fingerprint
        .split_once(':')
        .map(|(version, _)| version)
        .unwrap_or("v1")
}

/// SHA-256 hex digest of a single file's raw bytes.
pub fn file_digest(bytes: &[u8]) -> String {
    hatch_core::ids::digest_bytes(bytes)
}

/// Versioned SHA-256 over every regular file's relative path and raw bytes:
/// identifies the exact fixture a run used without revealing it.
pub fn fingerprint(dir: &Path) -> std::io::Result<String> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, String)>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let p = entry.path();
            let ty = entry.file_type()?;
            if ty.is_dir() {
                walk(&p, base, out)?;
            } else if ty.is_file() {
                let bytes = std::fs::read(&p)?;
                let rel = p
                    .strip_prefix(base)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, file_digest(&bytes)));
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unsupported non-regular file in fixture: {}", p.display()),
                ));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    Ok(fingerprint_digests(out))
}

/// [`fingerprint`] over (relative path, file SHA-256) pairs already computed
/// elsewhere, e.g. while copying a fixture, so both sides hash the same bytes.
pub fn fingerprint_digests(mut files: Vec<(String, String)>) -> String {
    files.sort();
    let mut parts = Vec::with_capacity(1 + files.len() * 2);
    parts.push(FINGERPRINT_VERSION);
    for (path, digest) in &files {
        parts.push(path.as_str());
        parts.push(digest.as_str());
    }
    format!("{FINGERPRINT_VERSION}:{}", hatch_core::ids::digest(&parts))
}

#[cfg(test)]
mod tests {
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
}
