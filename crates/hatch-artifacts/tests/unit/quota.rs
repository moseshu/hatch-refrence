use super::*;
use crate::store::{ArtifactKind, ArtifactStore};

#[test]
fn defaults_are_generous_but_bounded() {
    let q = Quota::default();
    assert_eq!(q.max_artifacts, 200);
    assert_eq!(q.max_total_bytes, 100 * 1024 * 1024);
    assert_eq!(q.max_file_bytes, 5 * 1024 * 1024);
    assert_eq!(human_bytes(512), "512 B");
    assert_eq!(human_bytes(1536), "1.5 KiB");
    assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MiB");
}

#[test]
fn each_limit_refuses_and_names_usage() {
    let usage = Usage {
        count: 199,
        total_bytes: 90 * 1024 * 1024,
    };
    let q = Quota::default();
    // Per-file limit.
    let e = check(&q, &usage, true, 6 * 1024 * 1024).unwrap_err();
    assert!(matches!(e, Error::QuotaExceeded(_)), "{e}");
    assert!(
        e.to_string().contains("6.0 MiB") && e.to_string().contains("5.0 MiB"),
        "{e}"
    );
    // Count limit (new artifact only).
    let e = check(
        &q,
        &Usage {
            count: 200,
            total_bytes: 0,
        },
        true,
        10,
    )
    .unwrap_err();
    assert!(e.to_string().contains("200/200"), "{e}");
    assert!(
        check(
            &q,
            &Usage {
                count: 200,
                total_bytes: 0
            },
            false,
            10
        )
        .is_ok(),
        "a new version of an existing artifact does not count"
    );
    // Total-bytes limit (new file itself fits the per-file cap).
    let big = Usage {
        count: 10,
        total_bytes: 98 * 1024 * 1024,
    };
    let e = check(&q, &big, false, 4 * 1024 * 1024).unwrap_err();
    assert!(
        e.to_string().contains("98.0 MiB") && e.to_string().contains("100.0 MiB"),
        "{e}"
    );
    // Zero means unlimited.
    let open = Quota {
        max_artifacts: 0,
        max_total_bytes: 0,
        max_file_bytes: 0,
    };
    assert!(check(
        &open,
        &Usage {
            count: 9999,
            total_bytes: u64::MAX / 2
        },
        true,
        1
    )
    .is_ok());
}

#[test]
fn usage_scan_counts_artifacts_and_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let s = ArtifactStore::new(&dir.path().join("artifacts"));
    let b1 = s
        .build(None, "一", ArtifactKind::Document, "hello", "test")
        .unwrap();
    s.build(
        Some(&b1.meta.id),
        "一",
        ArtifactKind::Document,
        "hello world, again",
        "test",
    )
    .unwrap();
    s.build(None, "二", ArtifactKind::Document, "xyz", "test")
        .unwrap();
    let u = usage(&dir.path().join("artifacts")).unwrap();
    assert_eq!(u.count, 2, "two artifacts, three versions");
    assert_eq!(
        u.total_bytes,
        5 + 18 + 3,
        "content bytes only, manifests excluded"
    );
}

#[test]
fn build_enforces_quota_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let s = ArtifactStore::new(&dir.path().join("artifacts")).with_quota(Quota {
        max_artifacts: 1,
        max_total_bytes: 100,
        max_file_bytes: 10,
    });
    s.build(None, "一", ArtifactKind::Document, "12345", "test")
        .unwrap();
    // Second artifact: count limit, and nothing is written.
    let e = s
        .build(None, "二", ArtifactKind::Document, "x", "test")
        .unwrap_err();
    assert!(matches!(e, Error::QuotaExceeded(_)), "{e}");
    assert_eq!(s.list().unwrap().len(), 1, "refused build writes nothing");
    // A new version of the first artifact is still allowed (bytes fit).
    s.build(
        Some(&s.list().unwrap()[0].id),
        "一",
        ArtifactKind::Document,
        "1234",
        "test",
    )
    .unwrap();
    // Per-file limit.
    let e = s
        .build(None, "三", ArtifactKind::Document, "12345678901", "test")
        .unwrap_err();
    assert!(e.to_string().contains("上限"), "{e}");
}

#[test]
fn empty_root_is_zero_usage() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(usage(dir.path()).unwrap(), Usage::default());
}
