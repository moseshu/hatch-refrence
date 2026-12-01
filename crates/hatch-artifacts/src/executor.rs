//! Executors for approved artifact actions.
//!
//! Both run only through [`hatch_tools::execute_approved`]: the approval
//! queue has already checked the status and the payload hash, and the
//! idempotency ledger guarantees a re-run never builds or shares twice.
//! They hold only the artifacts root — no network, no credentials.

use crate::quota::Quota;
use crate::share::ShareRegistry;
use crate::store::{ArtifactKind, ArtifactStore};
use crate::tools::{CreateArtifactPayload, DeliverArtifactPayload, ShareArtifactPayload};
use hatch_core::{Error, Result};
use hatch_tools::verification::{EffectState, EvidenceCheck, Verdict};
use hatch_tools::{ActionExecutor, ExecContext};
use std::path::PathBuf;

/// Build the artifact version described by the approved payload.
/// The store re-scans for secrets and sanitises HTML, so a payload that
/// changed after review (or slipped past the tool) still cannot smuggle
/// a secret into a file. The store also enforces the quota, so an
/// approved build that would break it fails here (never half-written).
pub struct CreateArtifactExecutor {
    pub root: PathBuf,
    pub quota: Quota,
}

impl CreateArtifactExecutor {
    pub fn new(root: PathBuf) -> CreateArtifactExecutor {
        CreateArtifactExecutor {
            root,
            quota: Quota::default(),
        }
    }

    pub fn with_quota(mut self, quota: Quota) -> CreateArtifactExecutor {
        self.quota = quota;
        self
    }
}

impl ActionExecutor for CreateArtifactExecutor {
    fn verify(
        &self,
        payload: &serde_json::Value,
        receipt: &str,
        _ctx: &ExecContext,
    ) -> Result<hatch_tools::verification::EvidenceCheck> {
        let p: CreateArtifactPayload = serde_json::from_value(payload.clone())?;
        let kind = ArtifactKind::parse(&p.kind)?;
        let (id, version) = parse_create_receipt(receipt, p.id.as_deref())?;
        let store = ArtifactStore::new(&self.root);
        // §5.1 item 1: read back the version this execution created,
        // never the latest — a later version must not stand in for it.
        let (_manifest, stored) = store.read_version(&id, Some(version))?;
        // §5.1 item 2: the stored bytes must equal the approved content
        // after the same processing the store applies on build (Html is
        // sanitised, Document is stored verbatim). Comparing raw
        // approved bytes fails every styled page.
        let expected = match kind {
            ArtifactKind::Html => crate::sanitize::sanitize_html(&p.content),
            ArtifactKind::Document => p.content.clone(),
        };
        // §5.1 item 3: the text must survive (see `text_retained`).
        let (text_ok, approved_text, stored_text) = text_retained(&p.content, &stored);
        let mut failures: Vec<&str> = Vec::new();
        if expected.as_bytes() != stored.as_bytes() {
            failures.push("第 2 项：存储版与清洗后审批内容不一致");
        }
        if !text_ok {
            failures.push("第 3 项：存储版丢失或改动正文（文本保留检查失败）");
        }
        let (expected_digest, observed_digest, reason) = if failures.is_empty() {
            (
                hatch_tools::checkpoint::content_hash(expected.as_bytes()),
                hatch_tools::checkpoint::content_hash(stored.as_bytes()),
                "独立回读与批准内容一致（清洗后内容与文本保留均通过）".to_string(),
            )
        } else if expected.as_bytes() != stored.as_bytes() {
            (
                hatch_tools::checkpoint::content_hash(expected.as_bytes()),
                hatch_tools::checkpoint::content_hash(stored.as_bytes()),
                format!("资源存在，但独立回读与批准内容不符；{}", failures.join("；")),
            )
        } else {
            // Item 2 agreed, item 3 did not: digest the retained text
            // so the two sides of the failed comparison stay visible.
            (
                hatch_tools::checkpoint::content_hash(approved_text.as_bytes()),
                hatch_tools::checkpoint::content_hash(stored_text.as_bytes()),
                format!("资源存在，但独立回读与批准内容不符；{}", failures.join("；")),
            )
        };
        Ok(EvidenceCheck {
            rule: "artifact-create-v1".into(),
            verdict: if failures.is_empty() { Verdict::Pass } else { Verdict::Fail },
            effect: EffectState::ConfirmedApplied,
            source: "artifact_store_read".into(),
            resource: id,
            expected_digest,
            observed_digest,
            reason,
            layer: Default::default(),
            enforced: true,
        })
    }

    fn kind(&self) -> &'static str {
        "create_artifact"
    }

    fn execute(&self, payload: &serde_json::Value, _ctx: &ExecContext) -> Result<String> {
        let p: CreateArtifactPayload = serde_json::from_value(payload.clone())?;
        let kind = ArtifactKind::parse(&p.kind)?;
        let built = ArtifactStore::new(&self.root)
            .with_quota(self.quota)
            .build(p.id.as_deref(), &p.title, kind, &p.content, &p.source)?;
        Ok(format!(
            "artifact {} v{} 已创建：{}",
            built.meta.id,
            built.manifest.version,
            built.path.display()
        ))
    }
}

/// §5.1 item 3, the text-retention check: the stored version must carry
/// the same text as the approved content. The extractor runs on both
/// sides with the same rules and never calls the sanitiser, so a
/// sanitiser that loses body text (e.g. the r3 3-byte case) fails here
/// even when item 2 agrees with it. This joins inline runs and retains
/// block boundaries. Direct regression tests cover rules shared by
/// the sanitizer and extractor (see the `text_extract` module docs).
/// Returns (retained, approved, stored).
fn text_retained(approved: &str, stored: &str) -> (bool, String, String) {
    let a = crate::text_extract::extract_flat_text(approved.as_bytes());
    let s = crate::text_extract::extract_flat_text(stored.as_bytes());
    (a == s, a, s)
}

/// Parse the create receipt `artifact {id} v{version} 已创建：{path}`
/// into (id, version). The payload id wins when the caller chose one;
/// the version always comes from the receipt, so verify reads the
/// version this execution created (§5.1 item 1).
fn parse_create_receipt(receipt: &str, payload_id: Option<&str>) -> Result<(String, u32)> {
    let rest = receipt
        .strip_prefix("artifact ")
        .ok_or_else(|| Error::Invalid("创建回执格式不正确".into()))?;
    let mut parts = rest.split_whitespace();
    let receipt_id = parts.next().unwrap_or("");
    let version_token = parts.next().unwrap_or("");
    let version = version_token
        .strip_prefix('v')
        .and_then(|n| n.parse::<u32>().ok())
        .ok_or_else(|| Error::Invalid("创建回执缺少版本号".into()))?;
    let id = match payload_id {
        Some(i) if !i.is_empty() => i.to_string(),
        _ => {
            if receipt_id.is_empty() {
                return Err(Error::Invalid("创建回执缺少 artifact id".into()));
            }
            receipt_id.to_string()
        }
    };
    Ok((id, version))
}

/// Mark an artifact shared and mint its share token. This is the
/// only code path that sets `shared = true`; the CLI and the tool
/// both go through the approval queue to get here. The token is
/// shown exactly once, in this execution result — the registry
/// stores only its hash.
pub struct ShareArtifactExecutor {
    pub root: PathBuf,
}

impl ActionExecutor for ShareArtifactExecutor {
    fn verify(
        &self,
        payload: &serde_json::Value,
        _receipt: &str,
        _ctx: &ExecContext,
    ) -> Result<hatch_tools::verification::EvidenceCheck> {
        let p: ShareArtifactPayload = serde_json::from_value(payload.clone())?;
        let meta = ArtifactStore::new(&self.root).get(&p.id)?;
        let expected = serde_json::json!([p.id, true]);
        let observed = serde_json::json!([meta.id, meta.shared]);
        Ok(hatch_tools::verification::EvidenceCheck::compare(
            "artifact-share-v1",
            "artifact_store_read",
            &p.id,
            expected.to_string().as_bytes(),
            observed.to_string().as_bytes(),
        ))
    }

    fn kind(&self) -> &'static str {
        "share_artifact"
    }

    fn execute(&self, payload: &serde_json::Value, ctx: &ExecContext) -> Result<String> {
        let p: ShareArtifactPayload = serde_json::from_value(payload.clone())?;
        let store = ArtifactStore::new(&self.root);
        let meta = store.mark_shared(&p.id, ctx.approval_id)?;
        let reg = ShareRegistry::new(&self.root);
        let (share, token) = reg.mint_or_existing(&p.id, Some(ctx.approval_id))?;
        ctx.db.audit(
            "executor",
            "artifact_shared",
            &format!(
                "{} share={} approval={}",
                meta.id, share.id, ctx.approval_id
            ),
        )?;
        Ok(match token {
            Some(t) => format!(
                "artifact {}（{}）已分享（审批 {}）\n分享链接：/v1/shared/{t}\n（token 只显示这一次，请妥善保存；撤销：`hatch artifact revoke {}`）",
                meta.id, meta.title, ctx.approval_id, share.id
            ),
            None => format!(
                "artifact {}（{}）已分享（审批 {} 已有分享 {}，token 只在首次执行时显示过）",
                meta.id, meta.title, ctx.approval_id, share.id
            ),
        })
    }
}

/// Deliver the artifact described by the approved payload: the
/// single delivery entry point ([`ArtifactStore::deliver`]). The
/// returned message always contains the artifact's usable path — the
/// model must quote it to the user, not paraphrase it away. Delivery
/// requires the artifact to be shared first; an unshared id fails
/// here (the tool already refuses it at approval time, this is
/// defence in depth).
pub struct DeliverArtifactExecutor {
    pub root: PathBuf,
}

impl ActionExecutor for DeliverArtifactExecutor {
    fn verify(
        &self,
        payload: &serde_json::Value,
        _receipt: &str,
        _ctx: &ExecContext,
    ) -> Result<hatch_tools::verification::EvidenceCheck> {
        let p: DeliverArtifactPayload = serde_json::from_value(payload.clone())?;
        let store = ArtifactStore::new(&self.root);
        let meta = store.get(&p.id)?;
        // read_version also validates the content checksum.
        let _ = store.read_version(&p.id, None)?;
        let expected = serde_json::json!([p.id, true, true]);
        let observed = serde_json::json!([meta.id, meta.delivered, meta.shared]);
        Ok(hatch_tools::verification::EvidenceCheck::compare(
            "artifact-deliver-v1",
            "artifact_store_read",
            &p.id,
            expected.to_string().as_bytes(),
            observed.to_string().as_bytes(),
        ))
    }

    fn kind(&self) -> &'static str {
        "deliver_artifact"
    }

    fn execute(&self, payload: &serde_json::Value, _ctx: &ExecContext) -> Result<String> {
        let p: DeliverArtifactPayload = serde_json::from_value(payload.clone())?;
        ArtifactStore::new(&self.root).deliver(&p.id)
    }
}

/// Build the `hatch artifact share` approval payload. Shared by the CLI
/// command and (via the tool) the agent; the executor above is what
/// consumes it after approval.
pub fn share_approval_payload(id: &str) -> Result<serde_json::Value> {
    if id.trim().is_empty() {
        return Err(Error::Invalid("artifact id must not be empty".into()));
    }
    Ok(serde_json::to_value(ShareArtifactPayload { id: id.to_string() })?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hatch_policy::{ActionClass, ApprovalQueue, NewApproval};
    use hatch_store::Db;
    use hatch_tools::{execute_approved, ExecutorRegistry, ExecOutcome};
    use serde_json::json;
    use std::sync::Arc;

    fn setup() -> (Db, tempfile::TempDir, PathBuf, ExecutorRegistry) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("artifacts");
        let reg = ExecutorRegistry::new()
            .with(Arc::new(CreateArtifactExecutor::new(root.clone())))
            .with(Arc::new(ShareArtifactExecutor { root: root.clone() }));
        (Db::open_in_memory().unwrap(), dir, root, reg)
    }

    fn submit_share(db: &Db, id: &str) -> String {
        let now = hatch_core::time::now();
        ApprovalQueue::new(db)
            .submit(
                &NewApproval {
                    turn_id: String::new(),
                    idempotency_key: format!("share-{id}"),
                    kind: "share_artifact".into(),
                    class: ActionClass::SendMessage,
                    title: format!("分享 {id}"),
                    preview: String::new(),
                    payload: json!({"id": id}),
                    reasons: vec![],
                    origin: "test".into(),
                    ttl: chrono::Duration::hours(1),
                },
                &now,
            )
            .unwrap()
            .id()
            .to_string()
    }

    #[test]
    fn share_without_approval_does_not_mark_shared() {
        let (db, _d, root, reg) = setup();
        let store = ArtifactStore::new(&root);
        let built = store.build(None, "周报", ArtifactKind::Document, "内容", "test").unwrap();
        let id = built.meta.id.clone();
        // Only submitting the approval must not share anything.
        let approval_id = submit_share(&db, &id);
        assert!(!store.get(&id).unwrap().shared);
        // Pending approval cannot execute.
        let now = hatch_core::time::now();
        assert!(execute_approved(&db, &reg, &approval_id, &now).is_err());
        assert!(!store.get(&id).unwrap().shared);
        // Approving (decide + execute) marks it shared, exactly once.
        ApprovalQueue::new(&db).decide(&approval_id, true, "", &now).unwrap();
        assert!(matches!(execute_approved(&db, &reg, &approval_id, &now).unwrap(), ExecOutcome::Executed(_)));
        let meta = store.get(&id).unwrap();
        assert!(meta.shared);
        assert_eq!(meta.shared_approval_id.as_deref(), Some(approval_id.as_str()));
    }

    #[test]
    fn share_executor_mints_token_shown_once() {
        let (db, _d, root, reg) = setup();
        let store = ArtifactStore::new(&root);
        let built = store
            .build(None, "周报", ArtifactKind::Document, "内容", "test")
            .unwrap();
        let id = built.meta.id.clone();
        let approval_id = submit_share(&db, &id);
        let now = hatch_core::time::now();
        ApprovalQueue::new(&db)
            .decide(&approval_id, true, "", &now)
            .unwrap();
        let outcome = execute_approved(&db, &reg, &approval_id, &now).unwrap();
        let msg = match outcome {
            ExecOutcome::Executed(m) => m,
            other => panic!("unexpected outcome: {other:?}"),
        };
        // The execution result is the one place the token appears.
        let token = msg
            .split("/v1/shared/")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or_else(|| panic!("share link with token in result: {msg}"))
            .to_string();
        assert!(store.get(&id).unwrap().shared);
        // The registry file holds only the hash, never the token.
        let raw = std::fs::read_to_string(root.join("shares.json")).unwrap();
        assert!(
            !raw.contains(&token),
            "plaintext token must never be stored"
        );
        // The token resolves; a second approval for the same artifact
        // mints a second token (different approval id).
        let (rec, _manifest, _content) = crate::share::resolve_share(&store, &token).unwrap();
        assert_eq!(rec.artifact_id, id);
        assert_eq!(rec.approval_id.as_deref(), Some(approval_id.as_str()));
    }

    #[test]
    fn create_executor_rejects_secrets_even_if_tool_did_not() {
        let (db, _d, root, reg) = setup();
        let now = hatch_core::time::now();
        let q = ApprovalQueue::new(&db);
        let id = q
            .submit(
                &NewApproval {
                    turn_id: String::new(),
                    idempotency_key: "create-secret".into(),
                    kind: "create_artifact".into(),
                    class: ActionClass::WriteFile,
                    title: "x".into(),
                    preview: String::new(),
                    payload: json!({"id": null, "title": "x", "kind": "document", "content": "password = hunter22", "source": "test"}),
                    reasons: vec![],
                    origin: "test".into(),
                    ttl: chrono::Duration::hours(1),
                },
                &now,
            )
            .unwrap()
            .id()
            .to_string();
        q.decide(&id, true, "", &now).unwrap();
        assert!(matches!(execute_approved(&db, &reg, &id, &now).unwrap(), ExecOutcome::Failed(_)));
        assert!(ArtifactStore::new(&root).list().unwrap().is_empty());
    }

    // -- §5.1 artifact-create-v1 -------------------------------------

    fn exec_ctx<'a>(db: &'a Db) -> ExecContext<'a> {
        ExecContext {
            db,
            now: hatch_core::time::now(),
            approval_id: "test-approval",
            origin: "test",
            cancel: None,
        }
    }

    fn create_payload(id: Option<&str>, kind: &str, content: &str) -> serde_json::Value {
        json!({"id": id, "title": "t", "kind": kind, "content": content, "source": "test"})
    }

    /// Drive execute() then verify() through the real receipt, like the
    /// turn-end verification does.
    fn execute_and_verify(
        root: &PathBuf,
        db: &Db,
        payload: &serde_json::Value,
    ) -> (String, EvidenceCheck) {
        let exec = CreateArtifactExecutor::new(root.clone());
        let receipt = exec.execute(payload, &exec_ctx(db)).unwrap();
        let check = exec.verify(payload, &receipt, &exec_ctx(db)).unwrap();
        (receipt, check)
    }

    #[test]
    fn verify_passes_a_styled_page_after_sanitising() {
        // §5.1 item 2: a page with <style>, class attributes and https
        // links used to fail verify (raw approved bytes vs stored
        // bytes). It must pass now: stored == sanitize(approved).
        let (_db, _dir, root, _reg) = setup();
        let db = Db::open_in_memory().unwrap();
        let html = "<style>p{color:red}</style><p class=\"card\">正文</p><a href=\"https://example.com/x\">外链</a><a href=\"#sec\">内链</a>";
        let payload = create_payload(None, "html", html);
        let (_receipt, check) = execute_and_verify(&root, &db, &payload);
        assert_eq!(check.verdict, Verdict::Pass, "{}", check.reason);
        assert_eq!(check.rule, "artifact-create-v1");
    }

    #[test]
    fn verify_passes_a_plain_document_unchanged() {
        let (_db, _dir, root, _reg) = setup();
        let db = Db::open_in_memory().unwrap();
        let payload = create_payload(None, "document", "# 标题\n\n正文 1 < 2 & 3\n");
        let (_receipt, check) = execute_and_verify(&root, &db, &payload);
        assert_eq!(check.verdict, Verdict::Pass, "{}", check.reason);
    }

    #[test]
    fn verify_catches_the_r3_three_byte_case_at_item_3() {
        // r3: the approved content had a full body, but the stored
        // version held only "\n\n\n". Simulate that stored state (with
        // a matching manifest checksum, so read_version lets it
        // through) and require verify to fail — and to name item 3,
        // the text-retention check, as the failure.
        let (_db, _dir, root, _reg) = setup();
        let db = Db::open_in_memory().unwrap();
        let html = r#"<style>.tag::after { content: "<style </stylex>"; }</StYlE><p>第一段正文</p><p>第二段正文 123</p>"#;
        let payload = create_payload(Some("art-r3"), "html", html);
        let exec = CreateArtifactExecutor::new(root.clone());
        let receipt = exec.execute(&payload, &exec_ctx(&db)).unwrap();
        let (_, stored) = ArtifactStore::new(&root).read_version("art-r3", Some(1)).unwrap();
        assert_eq!(stored, "<p>第一段正文</p><p>第二段正文 123</p>");
        let check = exec.verify(&payload, &receipt, &exec_ctx(&db)).unwrap();
        assert_eq!(check.verdict, Verdict::Pass, "{}", check.reason);
        // Overwrite the stored version with the 3-byte husk.
        let dir = root.join("art-r3").join("v1");
        std::fs::write(dir.join("content.html"), "\n\n\n").unwrap();
        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap();
        raw["checksum"] = serde_json::Value::String(hex::encode(
            <sha2::Sha256 as sha2::Digest>::digest(b"\n\n\n"),
        ));
        std::fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&raw).unwrap()).unwrap();
        let check = exec.verify(&payload, &receipt, &exec_ctx(&db)).unwrap();
        assert_eq!(check.verdict, Verdict::Fail, "{}", check.reason);
        assert!(check.reason.contains("第 3 项"), "reason must name item 3: {}", check.reason);
    }

    #[test]
    fn verify_preserves_blocks_and_legacy_references() {
        let (db, _dir, root, _reg) = setup();
        let html = "<section>10</section><section>20 &amp &#65</section>";
        let payload = create_payload(Some("art-blocks"), "html", html);
        let (_, check) = execute_and_verify(&root, &db, &payload);
        assert_eq!(check.verdict, Verdict::Pass, "{}", check.reason);
        let (_, stored) = ArtifactStore::new(&root).read_version("art-blocks", Some(1)).unwrap();
        assert_eq!(stored, "<div>10</div><div>20 &amp; &#65;</div>");
        assert!(!text_retained(html, "<p>1020 &amp; A</p>").0);
        assert!(!text_retained(html, "<p>10 20 &amp; A</p>").0);
        assert!(!text_retained(html, "<div>10</div><div>20 &amp;amp &amp;#65</div>").0);
    }

    #[test]
    fn verify_keeps_body_after_dropped_elements() {
        let (db, _dir, root, _reg) = setup();
        let store = ArtifactStore::new(&root);
        for (index, dropped) in [
            r#"<SVG width="1" height="1"/>"#,
            "<math display/>",
            "<svg data-value=/>discarded</svg>",
            r#"<svg><svg width="1"/></svg>"#,
            "<svg:marker></svg:marker>",
            "<svg><![CDATA[</svg>]]><text>discarded</text></svg>",
            "<template><!-- <template> --></template>",
            "<template><template-example></template-example><template>discarded</template></template>",
            r#"<template><span title="</template>">discarded</span></template>"#,
            r#"<template><script>const t = "</template>";</script>discarded</template>"#,
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("art-dropped-{index}");
            let html = format!("{dropped}<p>正文 123</p>");
            let payload = create_payload(Some(&id), "html", &html);
            let (_, check) = execute_and_verify(&root, &db, &payload);
            assert_eq!(check.verdict, Verdict::Pass, "{dropped}: {}", check.reason);
            let (_, stored) = store.read_version(&id, Some(1)).unwrap();
            assert_eq!(stored, "<p>正文 123</p>", "{dropped}");
            assert_eq!(
                crate::text_extract::extract_flat_text(html.as_bytes()),
                "正文 123",
                "{dropped}",
            );
        }
    }

    #[test]
    fn verify_passes_pages_using_tags_outside_the_allowlist() {
        // Inline tags the sanitiser drops (content kept) and entity
        // references must not fail item 3 on a page that lost nothing.
        let (_db, _dir, root, _reg) = setup();
        let db = Db::open_in_memory().unwrap();
        let html = "<section><p>价格 <mark>4600</mark> 元，见文献<sup>[3]</sup>。</p>\
                    <dl><dt>R&amp;D</dt> <dd>&lt;5%&nbsp;&mdash;&#20013;</dd></dl>\
                    <p><small>注</small> <time>2026</time></p></section>";
        let payload = create_payload(None, "html", html);
        let (_receipt, check) = execute_and_verify(&root, &db, &payload);
        assert_eq!(check.verdict, Verdict::Pass, "{}", check.reason);
    }

    #[test]
    fn text_retention_fails_on_its_own_when_item_2_agrees() {
        // The r3 shape: the sanitiser itself loses body text, so the
        // stored bytes equal the expected bytes (item 2 passes) and
        // only item 3 can catch it. Pin the item-3 predicate directly.
        let approved = "<p>第一段正文</p><p>第二段正文 123</p>";
        let husk = "\n\n\n";
        assert!(!text_retained(approved, husk).0);
        // Partial loss, alteration and reordering also fail.
        assert!(!text_retained(approved, "<p>第一段正文</p>").0);
        assert!(!text_retained(approved, "<p>第一段正文</p><p>第二段正文 124</p>").0);
        assert!(!text_retained(approved, "<p>第二段正文 123</p><p>第一段正文</p>").0);
        // Sanitised output of a styled, entity-bearing page passes.
        let styled = "<style>p{}</style><p class=\"x\">a &amp; b <mark>c</mark>&nbsp;d</p>";
        assert!(text_retained(styled, &crate::sanitize::sanitize_html(styled)).0);
        // A double-escaped entity (the old sanitiser bug) fails.
        assert!(!text_retained("<p>R&amp;D</p>", "<p>R&amp;amp;D</p>").0);
    }

    #[test]
    fn verify_reads_the_receipt_version_not_the_latest() {
        // §5.1 item 1: build v1 and v2, then verify against the v1
        // receipt — it must read v1 even though v2 exists, and the v2
        // receipt must read v2.
        let (_db, _dir, root, _reg) = setup();
        let db = Db::open_in_memory().unwrap();
        let exec = CreateArtifactExecutor::new(root.clone());
        let a = create_payload(Some("art-ver"), "html", "<p>版本一</p>");
        let receipt1 = exec.execute(&a, &exec_ctx(&db)).unwrap();
        assert!(receipt1.contains(" v1 "), "{receipt1}");
        let b = create_payload(Some("art-ver"), "html", "<p>版本二</p>");
        let receipt2 = exec.execute(&b, &exec_ctx(&db)).unwrap();
        assert!(receipt2.contains(" v2 "), "{receipt2}");
        // v1 receipt + v1 payload: pass. v1 receipt + v2 payload: fail
        // (it reads v1, whose content is not sanitize(v2 payload)).
        let check = exec.verify(&a, &receipt1, &exec_ctx(&db)).unwrap();
        assert_eq!(check.verdict, Verdict::Pass, "{}", check.reason);
        let check = exec.verify(&b, &receipt1, &exec_ctx(&db)).unwrap();
        assert_eq!(check.verdict, Verdict::Fail, "{}", check.reason);
        // v2 receipt + v2 payload: pass.
        let check = exec.verify(&b, &receipt2, &exec_ctx(&db)).unwrap();
        assert_eq!(check.verdict, Verdict::Pass, "{}", check.reason);
        // A receipt for a version that does not exist errors out
        // instead of silently reading the latest.
        let bad = exec.verify(&a, "artifact art-ver v9 已创建：/x", &exec_ctx(&db));
        assert!(bad.is_err(), "missing version must error, got {bad:?}");
    }

    #[test]
    fn parse_create_receipt_accepts_both_id_sources() {
        assert_eq!(
            parse_create_receipt("artifact art-1 v2 已创建：/tmp/x", None).unwrap(),
            ("art-1".to_string(), 2)
        );
        // Payload id wins; the version still comes from the receipt.
        assert_eq!(
            parse_create_receipt("artifact art-1 v3 已创建：/tmp/x", Some("art-9")).unwrap(),
            ("art-9".to_string(), 3)
        );
        assert!(parse_create_receipt("artifact art-1 已创建：/tmp/x", None).is_err());
        assert!(parse_create_receipt("garbage", None).is_err());
    }
}
