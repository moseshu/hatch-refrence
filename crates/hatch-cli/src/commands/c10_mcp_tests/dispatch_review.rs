//! A second connection changes consent while the judge holds a prepared call.

use super::*;
use hatch_tools::intent::{
    IntentGateMode, IntentJudge, IntentJudgeInput, IntentJudgement, IntentReview, IntentVerdict,
};

struct ChangeDuringReview<'a> {
    lab: &'a Lab,
    restore_original: bool,
}

impl IntentJudge for ChangeDuringReview<'_> {
    fn version(&self) -> &str {
        "change-during-review"
    }

    fn judge(&self, _: &IntentJudgeInput, _: &CancelToken) -> hatch_core::Result<IntentJudgement> {
        self.lab.serve(&[lookup("Updated lookup", json!({"order": {"type": "string"}}))]);
        let mut other = self.lab.open();
        if self.restore_original {
            // Even if the original digest returns, its previous epoch is stale.
            self.lab.serve(&[v1()]);
            other = self.lab.open();
        }
        let trust = hatch_mcp::TrustStore::new(&other.db);
        let held = trust.get(SERVER, TOOL)?.unwrap();
        assert_eq!(held.epoch, 1);
        trust.confirm(SERVER, TOOL, &held.observed_digest, &hatch_core::time::now())?;
        grant_for(&other, &["mcp:lab/lookup"]);
        Ok(IntentJudgement {
            verdict: IntentVerdict::Allow,
            reason: "lookup".into(),
            failure: None,
        })
    }
}

#[test]
fn stale_request_after_review_neither_queues_nor_revokes_new_grant() {
    check_stale_request(false);
}

#[test]
fn restoring_same_definition_during_review_still_rejects_previous_epoch() {
    check_stale_request(true);
}

fn check_stale_request(restore_original: bool) {
    let lab = Lab::new();
    let app = lab.open();
    let judge = ChangeDuringReview { lab: &lab, restore_original };
    let mut ctx = context(&app);
    ctx.intent_review = Some(IntentReview {
        judge: &judge,
        intent: "lookup".into(),
        turn_id: "review".into(),
        context_missing: false,
        mode: IntentGateMode::Observe,
    });
    let tool = app.mcp().tool(SERVER, TOOL).unwrap();
    let call = hatch_llm::ToolCall {
        id: "lookup".into(),
        name: tool.spec().name,
        arguments: json!({"order": "A-1"}),
    };
    let out = hatch_tools::dispatch_call(
        &hatch_tools::Registry::new().with(tool),
        &app.executors(true).unwrap(),
        &app.policy().unwrap(),
        &call,
        &ctx,
    );
    assert!(out.content.contains("未提交审批"), "{}", out.content);
    assert!(out.approval_id.is_none());
    assert!(ApprovalQueue::new(&app.db).list(None).unwrap().is_empty());
    assert_eq!(lab.calls(), 0);
    let grants = hatch_policy::GrantStore::new(&app.db).list().unwrap();
    assert_eq!(grants.len(), 1);
    assert!(!grants[0].revoked);
    assert_eq!(grants[0].used, 0);

    // The same call under the newly confirmed version can still use the grant.
    dispatch(&lab.open(), "A-1");
    assert_eq!(lab.calls(), 1);
}
