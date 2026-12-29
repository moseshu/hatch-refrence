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
use hatch_tools::{ActionExecutor, ExecContext, WriteTarget};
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
    fn write_target(&self, payload: &serde_json::Value) -> WriteTarget {
        let id = payload["id"].as_str().unwrap_or("");
        WriteTarget::at(&["artifact", id], payload.clone())
    }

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
    fn write_target(&self, payload: &serde_json::Value) -> WriteTarget {
        WriteTarget::at(&["artifact", payload["id"].as_str().unwrap_or("")], serde_json::json!({"do": "share"}))
    }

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
    fn write_target(&self, payload: &serde_json::Value) -> WriteTarget {
        WriteTarget::at(&["artifact", payload["id"].as_str().unwrap_or("")], serde_json::json!({"do": "deliver"}))
    }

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
#[path = "../tests/unit/executor.rs"]
mod tests;
