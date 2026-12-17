use super::*;

fn store() -> (tempfile::TempDir, ArtifactStore) {
    let d = tempfile::tempdir().unwrap();
    let s = ArtifactStore::new(&d.path().join("artifacts"));
    (d, s)
}

#[test]
fn versioning_keeps_v1_after_v2_and_checksums() {
    let (_d, s) = store();
    let b1 = s.build(None, "周报", ArtifactKind::Document, "# 第一周\n", "cli").unwrap();
    assert_eq!(b1.manifest.version, 1);
    assert_eq!(b1.manifest.checksum, checksum_hex("# 第一周\n".as_bytes()));
    let id = b1.meta.id.clone();
    let b2 = s.build(Some(&id), "周报", ArtifactKind::Document, "# 第二周\n", "cli").unwrap();
    assert_eq!(b2.manifest.version, 2);
    let (m1, c1) = s.read_version(&id, Some(1)).unwrap();
    assert_eq!(c1, "# 第一周\n");
    assert_eq!(m1.checksum, checksum_hex("# 第一周\n".as_bytes()));
    let (m2, c2) = s.read_version(&id, None).unwrap();
    assert_eq!(m2.version, 2);
    assert_eq!(c2, "# 第二周\n");
    let meta = s.get(&id).unwrap();
    assert_eq!(meta.versions, vec![1, 2]);
    assert!(!meta.shared && !meta.delivered, "write-only is not shared or delivered");
}

#[test]
fn secret_content_is_rejected_without_echoing_the_value() {
    let (_d, s) = store();
    let err = s.build(None, "笔记", ArtifactKind::Document, "我的密码：hunter22x", "cli").unwrap_err();
    assert!(matches!(err, Error::SecretRejected(_)), "{err}");
    assert!(!err.to_string().contains("hunter22x"), "secret value must not leak: {err}");
    assert!(s.list().unwrap().is_empty(), "rejected build writes nothing");
}

#[test]
fn html_kind_is_sanitised_at_build() {
    let (_d, s) = store();
    let b = s.build(None, "卡片", ArtifactKind::Html, "<p>好</p><script>坏</script>", "cli").unwrap();
    let (_, content) = s.read_version(&b.meta.id, None).unwrap();
    assert!(content.contains("好") && !content.contains("script"));
}

#[test]
fn deliver_requires_share_first() {
    let (_d, s) = store();
    let b = s.build(None, "周报", ArtifactKind::Document, "内容", "cli").unwrap();
    assert!(s.deliver(&b.meta.id).is_err(), "unshared artifact must not deliver");
    assert!(!s.get(&b.meta.id).unwrap().delivered);
    s.mark_shared(&b.meta.id, "appr_1").unwrap();
    let msg = s.deliver(&b.meta.id).unwrap();
    assert!(msg.contains(&b.path.display().to_string()), "delivery message must carry the link: {msg}");
    assert!(s.get(&b.meta.id).unwrap().delivered);
}

#[test]
fn unknown_kind_and_bad_ids_rejected() {
    assert!(ArtifactKind::parse("pdf").is_err());
    assert!(ArtifactKind::parse("document").is_ok());
    let (_d, s) = store();
    assert!(s.build(Some("../evil"), "t", ArtifactKind::Document, "x", "cli").is_err());
    assert!(s.get("../evil").is_err());
}
