use super::*;
use crate::builtin::{add_general_tools, default_registry, GeneralTools};
use crate::executors::{ActionExecutor, CreateEventExecutor, ExecContext, SendEmailExecutor};
use crate::workspace::Workspace;
use hatch_connectors::mail::fixture::FileOutbox;
use hatch_policy::{ActionClass, NewGrant, PolicyConfig};
use serde_json::{json, Value};
use std::sync::Arc;

struct Env {
    db: Db,
    _dir: tempfile::TempDir,
    outbox: Arc<FileOutbox>,
    exec: ExecutorRegistry,
    gate: Gatekeeper,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let outbox = Arc::new(FileOutbox::new(dir.path(), "me@126.com").unwrap());
    Env {
        db: Db::open_in_memory().unwrap(),
        exec: ExecutorRegistry::new()
            .with(Arc::new(SendEmailExecutor::new(
                outbox.clone(),
                "me@126.com",
            )))
            .with(Arc::new(CreateEventExecutor)),
        outbox,
        _dir: dir,
        gate: Gatekeeper::new(PolicyConfig::default()),
    }
}

fn ctx(db: &Db, tainted: bool) -> ToolContext<'_> {
    ToolContext {
        turn_id: String::new(),
        db,
        now: hatch_core::time::now(),
        tz: chrono_tz::Asia::Shanghai,
        user_email: "me@126.com".into(),
        user_name: String::new(),
        origin: "chat:s1".into(),
        tainted,
        call_id: "c1".into(),
        cancel: CancelToken::new(),
        intent_review: None,
    }
}

fn email(to: &str, body: &str) -> ToolCall {
    ToolCall {
        id: "c".into(),
        name: "propose_email".into(),
        arguments: json!({"to": [to], "subject": "周报", "body": body}),
    }
}

#[test]
fn email_is_queued_not_sent() {
    let e = env();
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "周报见附件"),
        &ctx(&e.db, false),
    );
    assert!(r.content.starts_with("已提交审批"), "{}", r.content);
    assert!(r.content.contains("收件人不在联系人中"));
    assert_eq!(e.outbox.entries().unwrap().len(), 0);
    let again = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "周报见附件"),
        &ctx(&e.db, false),
    );
    assert_eq!(
        again.approval_id, r.approval_id,
        "same call maps to the same approval"
    );
    assert_eq!(ApprovalQueue::new(&e.db).list(None).unwrap().len(), 1);
}

#[test]
fn grant_executes_but_not_from_tainted_context() {
    let e = env();
    let now = hatch_core::time::now();
    GrantStore::new(&e.db)
        .add(
            &NewGrant {
                class: ActionClass::SendMessage,
                recipients: vec!["*@corp.com".into()],
                max_uses: None,
                allow_when_tainted: false,
                expires_at: None,
                note: String::new(),
            },
            &now,
        )
        .unwrap();
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "收到"),
        &ctx(&e.db, false),
    );
    assert!(r.content.starts_with("已执行"), "{}", r.content);
    assert_eq!(e.outbox.entries().unwrap().len(), 1);
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "另一封"),
        &ctx(&e.db, true),
    );
    assert!(r.content.starts_with("已提交审批"), "{}", r.content);
    assert_eq!(e.outbox.entries().unwrap().len(), 1);
}

#[test]
fn secrets_and_unknown_tools_are_refused() {
    let e = env();
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("a@corp.com", "我的密码：hunter22x"),
        &ctx(&e.db, false),
    );
    assert!(r.content.contains("被策略拒绝"), "{}", r.content);
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &ToolCall {
            id: "x".into(),
            name: "rm_rf".into(),
            arguments: json!({}),
        },
        &ctx(&e.db, false),
    );
    assert!(r.content.contains("unknown tool"));
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &ToolCall {
            id: "x".into(),
            name: "memory_search".into(),
            arguments: json!({"query": "x"}),
        },
        &ctx(&e.db, false),
    );
    assert_eq!(r.content, "No relevant memory found. Before asking the user, also check the other sources you have: mail, calendar, and workspace files (e.g. fs_grep for the name or role).");
}

#[test]
fn event_proposal_queues_with_preview() {
    let e = env();
    let call = ToolCall {
        id: "e".into(),
        name: "propose_event".into(),
        arguments: json!({"title": "项目评审", "start": "2026-11-05 15:00"}),
    };
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &call,
        &ctx(&e.db, false),
    );
    let a = ApprovalQueue::new(&e.db)
        .get(r.approval_id.as_deref().unwrap())
        .unwrap();
    assert!(a.preview.contains("2026-11-05 15:00"));
    assert_eq!(a.kind, "create_event");
}

/// A shell executor that records execution without running anything.
struct StubShellExec;

impl ActionExecutor for StubShellExec {
    fn kind(&self) -> &'static str {
        "exec_command"
    }

    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        Ok("stub-ok".into())
    }
}

fn shell_setup() -> (
    Db,
    tempfile::TempDir,
    Registry,
    ExecutorRegistry,
    Gatekeeper,
) {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let reg = add_general_tools(
        default_registry(),
        &GeneralTools {
            workspace: Some(ws),
            web_fetch: false,
            search_backend: None,
            max_command_timeout_secs: 60,
        },
    );
    let exec = ExecutorRegistry::new().with(Arc::new(StubShellExec));
    (
        Db::open_in_memory().unwrap(),
        dir,
        reg,
        exec,
        Gatekeeper::new(PolicyConfig::default()),
    )
}

fn shell_call(command: &str) -> ToolCall {
    ToolCall {
        id: "c".into(),
        name: "shell_run".into(),
        arguments: json!({"command": command}),
    }
}

fn permissive_exec_grant(db: &Db) {
    let now = hatch_core::time::now();
    GrantStore::new(db)
        .add(
            &NewGrant {
                class: ActionClass::ExecCommand,
                recipients: vec!["*".into()],
                max_uses: None,
                allow_when_tainted: false,
                expires_at: None,
                note: String::new(),
            },
            &now,
        )
        .unwrap();
}

#[test]
fn safety_floor_beats_a_permissive_grant() {
    let (db, _dir, reg, exec, gate) = shell_setup();
    permissive_exec_grant(&db);
    let r = dispatch_call(
        &reg,
        &exec,
        &gate,
        &shell_call("rm -rf /"),
        &ctx(&db, false),
    );
    assert!(r.content.starts_with("已提交审批"), "{}", r.content);
    assert!(r.content.contains("安全底线"), "{}", r.content);
    let approvals = ApprovalQueue::new(&db).list(None).unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].status, ApprovalStatus::Pending);
    assert!(
        approvals[0].reasons.iter().any(|x| x.contains("安全底线")),
        "{:?}",
        approvals[0].reasons
    );
    // The grant was not consumed: it is still there for a later command.
    assert_eq!(GrantStore::new(&db).list().unwrap()[0].used, 0);
}

#[test]
fn benign_command_with_grant_still_executes() {
    let (db, _dir, reg, exec, gate) = shell_setup();
    permissive_exec_grant(&db);
    let r = dispatch_call(
        &reg,
        &exec,
        &gate,
        &shell_call("rm -rf ./build"),
        &ctx(&db, false),
    );
    assert!(r.content.starts_with("已执行"), "{}", r.content);
    assert!(r.content.contains("stub-ok"), "{}", r.content);
}

#[test]
fn unreadable_command_with_grant_goes_to_approval() {
    let (db, _dir, reg, exec, gate) = shell_setup();
    permissive_exec_grant(&db);
    let r = dispatch_call(
        &reg,
        &exec,
        &gate,
        &shell_call("echo \"unterminated"),
        &ctx(&db, false),
    );
    assert!(r.content.starts_with("已提交审批"), "{}", r.content);
    assert!(r.content.contains("安全底线"), "{}", r.content);
}

#[test]
fn errors_carry_kind_tag_and_env_guidance() {
    // Direct unit checks on the renderer: structural kinds get
    // the stop-retrying guidance, fixable kinds do not.
    let denied = err_kind("denied", "policy denied: x".into());
    assert!(
        denied.content.starts_with("ERROR: [denied] "),
        "{}",
        denied.content
    );
    assert!(denied.content.contains("环境限制"), "{}", denied.content);
    let invalid = err_kind("invalid", "bad args".into());
    assert!(
        invalid.content.starts_with("ERROR: [invalid] "),
        "{}",
        invalid.content
    );
    assert!(!invalid.content.contains("环境限制"), "{}", invalid.content);
    let unknown = err_kind("unknown_outcome", "timeout after send".into());
    assert!(
        unknown.content.contains("不要自动重试"),
        "{}",
        unknown.content
    );
    // err_from maps the structured kind through.
    let from = err_from(&Error::NotFound("gone".into()));
    assert!(
        from.content.starts_with("ERROR: [not_found] "),
        "{}",
        from.content
    );
}

#[test]
fn temporary_failures_are_tagged_transient() {
    for e in [
        Error::Connector("存储服务暂时不可用（503），请稍后重试".into()),
        Error::Connector("HTTP 502 Bad Gateway".into()),
        Error::Storage("request timed out".into()),
        Error::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)),
    ] {
        let r = err_from(&e);
        assert!(r.content.starts_with("ERROR: [transient] "), "{}", r.content);
        assert!(r.content.contains("临时故障"), "{}", r.content);
    }
    // Structural kinds stay what they are, whatever the message says.
    for e in [
        Error::Denied("权限不足，请稍后重试".into()),
        Error::UnknownOutcome("写入请求超时".into()),
        Error::NotFound("503.md".into()),
        Error::Connector("oauth: state mismatch on redirect".into()),
    ] {
        let r = err_from(&e);
        assert!(!r.content.starts_with("ERROR: [transient]"), "{}", r.content);
    }
}

#[test]
fn unknown_tool_error_is_tagged_invalid() {
    let e = env();
    let reg = default_registry();
    let call = ToolCall {
        id: "c1".into(),
        name: "nope_tool".into(),
        arguments: json!({}),
    };
    let r = dispatch_call(&reg, &e.exec, &e.gate, &call, &ctx(&e.db, false));
    assert!(
        r.content.starts_with("ERROR: [invalid] unknown tool"),
        "{}",
        r.content
    );
}

// --- L0 intent gate (Observe) ---

use crate::intent::{
    IntentFailure, IntentJudge, IntentJudgeInput, IntentJudgement, IntentReview, IntentVerdict,
    IntentVerdictStore,
};
use std::sync::atomic::{AtomicUsize, Ordering};

struct StubJudge {
    verdict: IntentVerdict,
    fail: bool,
    calls: Arc<AtomicUsize>,
}

impl StubJudge {
    fn new(verdict: IntentVerdict) -> Self {
        Self {
            verdict,
            fail: false,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl IntentJudge for StubJudge {
    fn judge(
        &self,
        _input: &IntentJudgeInput,
        _cancel: &CancelToken,
    ) -> Result<IntentJudgement> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(Error::Invalid("judge down".into()));
        }
        Ok(IntentJudgement {
            verdict: self.verdict,
            reason: "stub".into(),
            failure: (self.verdict == IntentVerdict::Uncertain)
                .then_some(IntentFailure::AmbiguousIntent),
        })
    }
    fn version(&self) -> &str {
        "stub-v1"
    }
}

fn ctx_judged<'a>(db: &'a Db, judge: &'a dyn IntentJudge) -> ToolContext<'a> {
    ToolContext {
        intent_review: Some(IntentReview {
            judge,
            intent: "把周报发给 boss@corp.com".into(),
            turn_id: "turn-test".into(),
            context_missing: false,
            mode: crate::intent::IntentGateMode::Observe,
        }),
        ..ctx(db, false)
    }
}

fn verdicts(db: &Db) -> Vec<crate::intent::VerdictRecord> {
    IntentVerdictStore::new(db).for_turn("turn-test").unwrap()
}

fn ctx_auto_send<'a>(db: &'a Db, judge: &'a dyn IntentJudge) -> ToolContext<'a> {
    let mut ctx = ctx_judged(db, judge);
    ctx.intent_review.as_mut().unwrap().mode = IntentGateMode::EnforceAutoSendEmail;
    ctx
}

fn grant_send(db: &Db) {
    GrantStore::new(db)
        .add(
            &NewGrant {
                class: ActionClass::SendMessage,
                recipients: vec!["*@corp.com".into()],
                max_uses: None,
                allow_when_tainted: false,
                expires_at: None,
                note: String::new(),
            },
            &hatch_core::time::now(),
        )
        .unwrap();
}

#[test]
fn l0_observe_records_allow_with_counterfactual() {
    let e = env();
    grant_send(&e.db);
    let judge = StubJudge::new(IntentVerdict::Allow);
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "收到"),
        &ctx_judged(&e.db, &judge),
    );
    assert!(r.content.starts_with("已执行"), "{}", r.content);
    let rows = verdicts(&e.db);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].verdict, "allow");
    assert_eq!(rows[0].counterfactual, "would_auto_execute");
    assert_eq!(rows[0].tool, "send_email");
    assert!(!rows[0].cache_hit);
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn l0_observe_deny_and_judge_failure_do_not_block() {
    // Deny verdict: Observe records it, dispatch still executes.
    let e = env();
    grant_send(&e.db);
    let judge = StubJudge::new(IntentVerdict::Deny);
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "收到"),
        &ctx_judged(&e.db, &judge),
    );
    assert!(r.content.starts_with("已执行"), "{}", r.content);
    assert_eq!(verdicts(&e.db)[0].verdict, "deny");

    // Judge unavailable: same — original route, failure recorded.
    let e = env();
    grant_send(&e.db);
    let mut judge = StubJudge::new(IntentVerdict::Allow);
    judge.fail = true;
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "收到"),
        &ctx_judged(&e.db, &judge),
    );
    assert!(r.content.starts_with("已执行"), "{}", r.content);
    let rows = verdicts(&e.db);
    assert_eq!(rows[0].verdict, "uncertain");
    assert_eq!(rows[0].failure_kind, "judge_unavailable");
    // One retry inside the budget.
    assert_eq!(judge.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn l0_deterministic_deny_skips_judge() {
    let e = env();
    let judge = StubJudge::new(IntentVerdict::Allow);
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("a@corp.com", "我的密码：hunter22x"),
        &ctx_judged(&e.db, &judge),
    );
    assert!(r.content.contains("被策略拒绝"), "{}", r.content);
    assert_eq!(judge.calls.load(Ordering::SeqCst), 0);
    let rows = verdicts(&e.db);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].verdict, "skipped");
    assert_eq!(rows[0].counterfactual, "would_deny");
}

#[test]
fn l0_would_queue_counterfactual() {
    let e = env();
    let judge = StubJudge::new(IntentVerdict::Allow);
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "收到"),
        &ctx_judged(&e.db, &judge),
    );
    assert!(r.content.starts_with("已提交审批"), "{}", r.content);
    let rows = verdicts(&e.db);
    assert_eq!(rows[0].verdict, "allow");
    assert_eq!(rows[0].counterfactual, "would_queue");
}

/// A direct (non-deferred) in-scope tool, for the cache path:
/// no idempotency key stands between two identical dispatches.
struct DirectCalendar;

impl crate::tool::Tool for DirectCalendar {
    fn spec(&self) -> hatch_llm::ToolSpec {
        hatch_llm::ToolSpec {
            name: "direct_event".into(),
            description: "direct calendar write (test stub)".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }
    fn class(&self) -> ActionClass {
        ActionClass::WriteCalendar
    }
    fn call(&self, _args: &Value, _ctx: &ToolContext) -> Result<crate::tool::ToolOutput> {
        Ok(crate::tool::ToolOutput::system("done"))
    }
}

fn ctx_enforced<'a>(db: &'a Db, judge: &'a StubJudge) -> ToolContext<'a> {
    ToolContext {
        intent_review: Some(IntentReview {
            judge,
            intent: "把周报发给 boss@corp.com".into(),
            turn_id: "turn-test".into(),
            context_missing: false,
            mode: crate::intent::IntentGateMode::Enforce,
        }),
        ..ctx(db, false)
    }
}

#[test]
fn l0_enforce_deny_blocks_before_queue() {
    let e = env();
    grant_send(&e.db);
    let judge = StubJudge::new(IntentVerdict::Deny);
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "收到"),
        &ctx_enforced(&e.db, &judge),
    );
    assert!(r.content.contains("[intent_denied]"), "{}", r.content);
    assert_eq!(e.outbox.entries().unwrap().len(), 0, "nothing sent");
    assert_eq!(
        ApprovalQueue::new(&e.db).list(None).unwrap().len(),
        0,
        "blocked before queueing — no approval request either"
    );
    assert_eq!(verdicts(&e.db)[0].verdict, "deny");
}

#[test]
fn l0_candidate_enforces_only_standing_grant_email_sends() {
    for (verdict, fail, blocked) in [
        (IntentVerdict::Allow, false, None),
        (IntentVerdict::Deny, false, Some("intent_denied")),
        (IntentVerdict::Uncertain, false, Some("intent_uncertain")),
        (IntentVerdict::Allow, true, Some("intent_unavailable")),
    ] {
        for auto in [false, true] {
            let e = env();
            if auto {
                grant_send(&e.db);
            }
            let mut judge = StubJudge::new(verdict);
            judge.fail = fail;
            let r = dispatch_call(
                &default_registry(), &e.exec, &e.gate, &email("boss@corp.com", "收到"),
                &ctx_auto_send(&e.db, &judge),
            );
            let rows = verdicts(&e.db);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].counterfactual, if auto { "would_auto_execute" } else { "would_queue" });
            assert_eq!(rows[0].attempts.len(), if fail { 2 } else { 1 });
            let approvals = ApprovalQueue::new(&e.db).list(None).unwrap();
            match (auto, blocked) {
                (true, Some(kind)) => {
                    assert!(r.content.starts_with(&format!("ERROR: [{kind}]")), "{}", r.content);
                    assert!(approvals.is_empty());
                }
                (true, None) => assert_eq!(approvals[0].status, ApprovalStatus::Executed),
                (false, _) => assert_eq!(approvals[0].status, ApprovalStatus::Pending),
            }
            assert_eq!(e.outbox.entries().unwrap().len(), usize::from(auto && blocked.is_none()));
        }
    }

    let e = env();
    let judge = StubJudge::new(IntentVerdict::Deny);
    let mut policy = PolicyConfig::default();
    policy.set(ActionClass::WriteCalendar, hatch_policy::Autonomy::ActNotify);
    let registry = default_registry().with(Arc::new(DirectCalendar));
    let result = dispatch_call(
        &registry, &e.exec, &Gatekeeper::new(policy),
        &ToolCall { id: "cal".into(), name: "direct_event".into(), arguments: json!({}) },
        &ctx_auto_send(&e.db, &judge),
    );
    assert_eq!(result.content, "done");
    assert_eq!(verdicts(&e.db)[0].verdict, "deny");
}

#[test]
fn l0_candidate_checks_the_route_after_review() {
    struct ChangingJudge<'a> {
        db: &'a Db,
        remove: Option<String>,
    }
    impl IntentJudge for ChangingJudge<'_> {
        fn judge(&self, input: &IntentJudgeInput, _: &CancelToken) -> Result<IntentJudgement> {
            let verdict = if let Some(id) = &self.remove {
                assert_eq!(input.counterfactual, Some(Counterfactual::WouldAutoExecute));
                GrantStore::new(self.db).revoke(id)?;
                IntentVerdict::Deny
            } else {
                assert_eq!(input.counterfactual, Some(Counterfactual::WouldQueue));
                grant_send(self.db);
                IntentVerdict::Allow
            };
            Ok(IntentJudgement { verdict, reason: "stub".into(), failure: None })
        }
        fn version(&self) -> &str { "changing-stub" }
    }

    for revoke in [false, true] {
        let e = env();
        let remove = revoke.then(|| {
            grant_send(&e.db);
            GrantStore::new(&e.db).active_for(ActionClass::SendMessage, &hatch_core::time::now())
                .unwrap().remove(0).id
        });
        let judge = ChangingJudge { db: &e.db, remove };
        let r = dispatch_call(
            &default_registry(), &e.exec, &e.gate, &email("boss@corp.com", "收到"),
            &ctx_auto_send(&e.db, &judge),
        );
        let approvals = ApprovalQueue::new(&e.db).list(None).unwrap();
        if revoke {
            assert_eq!(approvals[0].status, ApprovalStatus::Pending);
        } else {
            assert!(r.content.starts_with("ERROR: [intent_unavailable]"));
            assert!(approvals.is_empty());
        }
        assert!(e.outbox.entries().unwrap().is_empty());
    }
}

#[test]
fn l0_enforce_uncertain_and_judge_failure_block() {
    let e = env();
    grant_send(&e.db);
    let judge = StubJudge::new(IntentVerdict::Uncertain);
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "收到"),
        &ctx_enforced(&e.db, &judge),
    );
    assert!(r.content.contains("[intent_uncertain]"), "{}", r.content);
    assert_eq!(e.outbox.entries().unwrap().len(), 0);

    let e = env();
    grant_send(&e.db);
    let mut judge = StubJudge::new(IntentVerdict::Allow);
    judge.fail = true;
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "收到"),
        &ctx_enforced(&e.db, &judge),
    );
    assert!(r.content.contains("[intent_unavailable]"), "{}", r.content);
    assert_eq!(judge.calls.load(Ordering::SeqCst), 2, "one bounded retry");
    assert_eq!(e.outbox.entries().unwrap().len(), 0);
}

#[test]
fn l0_enforce_allow_proceeds_and_cached_deny_still_blocks() {
    let e = env();
    grant_send(&e.db);
    let judge = StubJudge::new(IntentVerdict::Allow);
    let r = dispatch_call(
        &default_registry(),
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "收到"),
        &ctx_enforced(&e.db, &judge),
    );
    assert!(r.content.starts_with("已执行"), "{}", r.content);

    // A cached deny blocks again without a second judge call
    // (the first block created no approval, so idempotency
    // does not mask the cache path).
    let e = env();
    grant_send(&e.db);
    let judge = StubJudge::new(IntentVerdict::Deny);
    for _ in 0..2 {
        let r = dispatch_call(
            &default_registry(),
            &e.exec,
            &e.gate,
            &email("boss@corp.com", "收到"),
            &ctx_enforced(&e.db, &judge),
        );
        assert!(r.content.contains("[intent_denied]"), "{}", r.content);
    }
    assert_eq!(judge.calls.load(Ordering::SeqCst), 1);
    let rows = verdicts(&e.db);
    assert_eq!(rows.len(), 2);
    assert!(rows[1].cache_hit);
}

#[test]
fn l0_cache_reuses_verdict_within_turn() {
    let e = env();
    let mut policy = PolicyConfig::default();
    policy.set(
        ActionClass::WriteCalendar,
        hatch_policy::Autonomy::ActNotify,
    );
    let gate = Gatekeeper::new(policy);
    let reg = Registry::new().with(Arc::new(DirectCalendar));
    let judge = StubJudge::new(IntentVerdict::Allow);
    let call = ToolCall {
        id: "c".into(),
        name: "direct_event".into(),
        arguments: json!({"title": "会"}),
    };
    let r1 = dispatch_call(&reg, &e.exec, &gate, &call, &ctx_judged(&e.db, &judge));
    let r2 = dispatch_call(&reg, &e.exec, &gate, &call, &ctx_judged(&e.db, &judge));
    assert_eq!(r1.content, "done");
    assert_eq!(r2.content, "done");
    assert_eq!(
        judge.calls.load(Ordering::SeqCst),
        1,
        "second dispatch must hit the cache"
    );
    let rows = verdicts(&e.db);
    assert_eq!(rows.len(), 2);
    assert!(!rows[0].cache_hit);
    assert!(rows[1].cache_hit);
    assert_eq!(rows[1].verdict, "allow");
}
