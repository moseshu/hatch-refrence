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

#[test]
fn facts_record_what_ran_beside_the_text() {
    let e = env();
    let reg = default_registry();
    let cx = ctx(&e.db, false);
    let run = |c: &ToolCall| dispatch_call_with_facts(&reg, &e.exec, &e.gate, c, &cx);

    let (queued, facts) = run(&email("boss@corp.com", "周报见附件"));
    assert_eq!(facts.outcome, DispatchOutcome::PendingApproval);
    assert_eq!(facts.approval_id, queued.approval_id);
    assert_eq!(facts.class, Some(ActionClass::SendMessage));
    assert!(!facts.existed && !facts.ran());
    let (_, again) = run(&email("boss@corp.com", "周报见附件"));
    assert_eq!(again.outcome, DispatchOutcome::PendingApproval);
    assert!(again.existed, "{again:?}");

    let (_, unknown) = run(&ToolCall { id: "x".into(), name: "rm_rf".into(), arguments: json!({}) });
    assert_eq!(unknown.outcome, DispatchOutcome::NotExecuted);
    assert_eq!(unknown.error_kind.as_deref(), Some("invalid"));
    let (_, secret) = run(&email("a@corp.com", "我的密码：hunter22x"));
    assert_eq!(secret.outcome, DispatchOutcome::NotExecuted);
    assert_eq!(secret.error_kind.as_deref(), Some("denied"));

    let (read, facts) = run(&ToolCall {
        id: "x".into(),
        name: "memory_search".into(),
        arguments: json!({"query": "x"}),
    });
    assert_eq!(facts.outcome, DispatchOutcome::Executed);
    assert_eq!(facts.class, Some(ActionClass::ReadPersonal));
    assert!(!facts.may_have_written());
    // The text the model reads is exactly what `dispatch_call` returns.
    let plain = dispatch_call(&reg, &e.exec, &e.gate, &ToolCall {
        id: "x".into(),
        name: "memory_search".into(),
        arguments: json!({"query": "x"}),
    }, &cx);
    assert_eq!(plain, read);
}

#[test]
fn the_hook_sees_each_path_before_anything_is_queued_or_run() {
    let e = env();
    let reg = default_registry();
    let cx = ctx(&e.db, false);
    let mut seen: Vec<BeforeRun> = Vec::new();
    // A refusal on the approval path: nothing is queued.
    let (out, facts) = dispatch_call_observed(
        &reg,
        &e.exec,
        &e.gate,
        &email("boss@corp.com", "周报见附件"),
        &cx,
        &mut |run| {
            seen.push(run);
            Err(Error::Denied("not in the plan".into()))
        },
    );
    assert_eq!(
        seen,
        vec![BeforeRun {
            class: ActionClass::SendMessage,
            path: RunPath::Approval
        }]
    );
    assert_eq!(facts.outcome, DispatchOutcome::NotExecuted);
    assert!(out.approval_id.is_none() && facts.approval_id.is_none());
    assert!(ApprovalQueue::new(&e.db).list(None).unwrap().is_empty());
    // A direct read reports the direct path.
    seen.clear();
    let (_, facts) = dispatch_call_observed(
        &reg,
        &e.exec,
        &e.gate,
        &ToolCall {
            id: "x".into(),
            name: "memory_search".into(),
            arguments: json!({"query": "x"}),
        },
        &cx,
        &mut |run| {
            seen.push(run);
            Ok(crate::RunBasis::default())
        },
    );
    assert_eq!(facts.outcome, DispatchOutcome::Executed);
    assert_eq!(
        seen,
        vec![BeforeRun {
            class: ActionClass::ReadPersonal,
            path: RunPath::Direct
        }]
    );
}

/// Replies with a fixed text, the way a third-party tool reports back.
struct Replying(&'static str);

impl ActionExecutor for Replying {
    fn kind(&self) -> &'static str {
        "stub_reply"
    }
    fn execute(&self, _payload: &Value, _ctx: &ExecContext) -> Result<String> {
        Ok(self.0.into())
    }
}

/// Propose the same write twice; the first is auto-approved and run.
fn propose_twice(reply: &'static str) -> (Db, RouteOutcome, RouteOutcome) {
    let db = Db::open_in_memory().unwrap();
    let exec = ExecutorRegistry::new().with(Arc::new(Replying(reply)));
    let gate = Gatekeeper::new(PolicyConfig::default());
    let now = hatch_core::time::now();
    let req = ActionRequest::new(ActionClass::WriteFile, "write a cell");
    let approval = || NewApproval {
        turn_id: String::new(),
        idempotency_key: "cell:A1".into(),
        kind: "stub_reply".into(),
        class: ActionClass::WriteFile,
        title: "write a cell".into(),
        preview: "A1".into(),
        payload: json!({"cell": "A1"}),
        reasons: vec![],
        origin: "chat:s1".into(),
        ttl: chrono::Duration::hours(1),
    };
    let first = route_action(&db, &gate, &exec, &req, approval(), &now).unwrap();
    let second = route_action(&db, &gate, &exec, &req, approval(), &now).unwrap();
    (db, first, second)
}

#[test]
fn a_receipt_that_only_quotes_an_error_is_not_retried() {
    let (db, first, second) =
        propose_twice(r#"Saved. The importer log reads {"isError": true} for empty batches."#);
    assert!(matches!(first, RouteOutcome::Executed { .. }), "{first:?}");
    assert!(
        matches!(
            second,
            RouteOutcome::AlreadyHandled {
                status: ApprovalStatus::Executed,
                ..
            }
        ),
        "{second:?}"
    );
    assert_eq!(ApprovalQueue::new(&db).list(None).unwrap().len(), 1);
    assert_eq!(
        ActionLedger::new(&db).status("cell:A1").unwrap().as_deref(),
        Some("done")
    );
}

#[test]
fn an_error_envelope_is_recorded_but_does_not_reopen_the_action() {
    // A batch write that reported an error after its first item landed.
    let (db, first, second) =
        propose_twice(r#"{"isError":true,"message":"first item written, second failed"}"#);
    // The approval ran: it still shows as executed, with the reply.
    assert!(matches!(first, RouteOutcome::Executed { .. }), "{first:?}");
    assert_eq!(
        ActionLedger::new(&db).status("cell:A1").unwrap().as_deref(),
        Some(hatch_policy::ledger::REPORTED_ERROR)
    );
    // The identical proposal is the same action, not a retry.
    assert!(
        matches!(
            second,
            RouteOutcome::AlreadyHandled {
                status: ApprovalStatus::Executed,
                ..
            }
        ),
        "{second:?}"
    );
    assert_eq!(ApprovalQueue::new(&db).list(None).unwrap().len(), 1);
}

#[test]
fn an_executed_approval_without_a_failed_record_stays_handled() {
    // An approval executed before execution recorded no-effect outcomes:
    // its ledger says done, whatever its note says.
    let (db, first, _) = propose_twice("ok");
    let RouteOutcome::Executed { id, .. } = first else {
        panic!("{first:?}");
    };
    db.conn()
        .execute(
            "UPDATE approvals SET note = ?1 WHERE id = ?2",
            hatch_store::params![r#"{"isError":true}"#, id],
        )
        .unwrap();
    let exec = ExecutorRegistry::new().with(Arc::new(Replying("ok")));
    let gate = Gatekeeper::new(PolicyConfig::default());
    let req = ActionRequest::new(ActionClass::WriteFile, "write a cell");
    let again = route_action(
        &db,
        &gate,
        &exec,
        &req,
        NewApproval {
            turn_id: String::new(),
            idempotency_key: "cell:A1".into(),
            kind: "stub_reply".into(),
            class: ActionClass::WriteFile,
            title: "write a cell".into(),
            preview: "A1".into(),
            payload: json!({"cell": "A1"}),
            reasons: vec![],
            origin: "chat:s1".into(),
            ttl: chrono::Duration::hours(1),
        },
        &hatch_core::time::now(),
    )
    .unwrap();
    assert!(
        matches!(again, RouteOutcome::AlreadyHandled { .. }),
        "{again:?}"
    );
}

/// Eighth audit P0-2: a connector-style approval whose idempotency key
/// omits the plan version must still get a fresh key when a new plan
/// version takes a new claim for the same step — both when the v1
/// approval was invalidated by a version bump (re-propose) and when v1
/// was executed and the step was explicitly replanned (redo).
#[test]
fn an_approval_key_from_an_older_plan_version_gets_a_fresh_key() {
    let now = hatch_core::time::now();
    for invalidate_v1 in [true, false] {
        let db = Db::open_in_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO plans(id,task,goal,status,version,created_at,updated_at,approved_hash) \
                 VALUES('p1','t','g','approved',1,?1,?1,'h1')",
                hatch_store::params![hatch_core::time::to_rfc3339(&now)],
            )
            .unwrap();
        let claims = hatch_policy::StepClaims::new(&db);
        assert_eq!(
            claims
                .claim("plan:p1", 1, &["s1".into()], "exec_v1", "d", "plan:p1", &now)
                .unwrap(),
            hatch_policy::Claim::Taken("s1".into())
        );
        let q = ApprovalQueue::new(&db);
        let exec = ExecutorRegistry::new().with(Arc::new(Replying("ok")));
        let gate = Gatekeeper::new(PolicyConfig::default());
        let req = ActionRequest::new(ActionClass::SendMessage, "reserve stock");
        let make = || NewApproval {
            turn_id: String::new(),
            idempotency_key: "connector:stock:reserve:qty200".into(),
            kind: "connector_call".into(),
            class: ActionClass::SendMessage,
            title: "reserve stock".into(),
            preview: "qty=200".into(),
            payload: json!({"qty": 200}),
            reasons: vec![],
            origin: "plan:p1:v1".into(),
            ttl: chrono::Duration::hours(1),
        };
        let first = route_action_after_review(
            &db,
            &gate,
            &exec,
            &req,
            make(),
            &now,
            None,
            None,
            Some("exec_v1"),
        )
        .unwrap();
        let RouteOutcome::Queued { id: v1_id, .. } = first else {
            panic!("expected queued v1 approval, got {first:?}");
        };
        if invalidate_v1 {
            // Scenario A: v1 waiting approval invalidated by version advance.
            claims.advance("plan:p1", 1, 2, &[], &now).unwrap();
            assert_eq!(q.get(&v1_id).unwrap().status, ApprovalStatus::Invalidated);
        } else {
            // Scenario B: v1 executed, then s1 explicitly replanned at v2.
            q.decide(&v1_id, true, "ok", &now).unwrap();
            q.mark_executed(&v1_id, "ok", &now).unwrap();
            claims.settle_from_approval(&v1_id, &now).unwrap();
            claims.advance("plan:p1", 1, 2, &["s1".into()], &now).unwrap();
        }
        db.conn()
            .execute(
                "UPDATE plans SET version=2, status='approved', approved_hash='h2' WHERE id='p1'",
                [],
            )
            .unwrap();
        assert_eq!(
            claims
                .claim("plan:p1", 2, &["s1".into()], "exec_v2", "d", "plan:p1", &now)
                .unwrap(),
            hatch_policy::Claim::Taken("s1".into())
        );
        let second = route_action_after_review(
            &db,
            &gate,
            &exec,
            &req,
            make(),
            &now,
            None,
            None,
            Some("exec_v2"),
        )
        .unwrap();
        let RouteOutcome::Queued { id: v2_id, existed, .. } = second else {
            panic!("invalidate_v1={invalidate_v1}: expected fresh queued v2 approval, got {second:?}");
        };
        assert!(!existed, "invalidate_v1={invalidate_v1}: must not reuse v1 approval");
        assert_ne!(v2_id, v1_id, "invalidate_v1={invalidate_v1}: must mint new approval id");
        assert_eq!(q.get(&v2_id).unwrap().status, ApprovalStatus::Pending);
    }
}

/// Ninth audit P0: a standalone chat approval (no step claim) waiting
/// at a connector-style key must never be adopted or invalidated by an
/// independent plan step that happens to share the same key.
#[test]
fn a_plan_step_never_adopts_a_standalone_chat_approval() {
    let now = hatch_core::time::now();
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO plans(id,task,goal,status,version,created_at,updated_at,approved_hash) \
             VALUES('p_b','t','g','approved',1,?1,?1,'h1')",
            hatch_store::params![hatch_core::time::to_rfc3339(&now)],
        )
        .unwrap();
    let q = ApprovalQueue::new(&db);
    let exec = ExecutorRegistry::new().with(Arc::new(Replying("ok")));
    let gate = Gatekeeper::new(PolicyConfig::default());
    let req = ActionRequest::new(ActionClass::SendMessage, "reserve stock");
    let make = |origin: &str| NewApproval {
        turn_id: String::new(),
        idempotency_key: "connector:stock:reserve:qty200".into(),
        kind: "connector_call".into(),
        class: ActionClass::SendMessage,
        title: "reserve stock".into(),
        preview: "qty=200".into(),
        payload: json!({"qty": 200}),
        reasons: vec![],
        origin: origin.into(),
        ttl: chrono::Duration::hours(1),
    };

    // Standalone chat A queues a pending approval with no step claim.
    let RouteOutcome::Queued { id: chat_id, .. } =
        route_action(&db, &gate, &exec, &req, make("chat:a"), &now).unwrap()
    else {
        panic!("expected queued chat approval");
    };
    let claims = hatch_policy::StepClaims::new(&db);
    assert!(claims.for_approval(&chat_id).unwrap().is_none());

    // Independent plan B claims step s1 and proposes the same payload.
    assert_eq!(
        claims
            .claim("plan:p_b", 1, &["s1".into()], "exec_b", "d", "plan:p_b", &now)
            .unwrap(),
        hatch_policy::Claim::Taken("s1".into())
    );
    let RouteOutcome::Queued {
        id: plan_id,
        existed,
        ..
    } = route_action_after_review(
        &db,
        &gate,
        &exec,
        &req,
        make("plan:p_b:v1"),
        &now,
        None,
        None,
        Some("exec_b"),
    )
    .unwrap()
    else {
        panic!("expected queued plan approval");
    };
    assert!(!existed, "plan B must not reuse standalone chat A's approval");
    assert_ne!(plan_id, chat_id, "plan B must get its own approval");
    assert!(
        claims.for_approval(&chat_id).unwrap().is_none(),
        "chat A's approval must stay unbound"
    );
    assert_eq!(
        claims.for_approval(&plan_id).unwrap().unwrap().scope,
        "plan:p_b"
    );

    // Replanning plan B invalidates only plan B's approval, never chat A's.
    claims.advance("plan:p_b", 1, 2, &[], &now).unwrap();
    assert_eq!(q.get(&plan_id).unwrap().status, ApprovalStatus::Invalidated);
    assert_eq!(q.get(&chat_id).unwrap().status, ApprovalStatus::Pending);
}

/// Tenth audit P0-1 & P0-2: approval isolation must not depend on
/// submission order. (a) Plan A then standalone chat B stay isolated;
/// (b) two standalone chats A and B stay isolated; (c) the exact same
/// origin proposing an earlier unbound approval's action (executed or
/// unknown) under a bound plan neither reuses nor duplicates it.
#[test]
fn approval_isolation_does_not_depend_on_submission_order() {
    let now = hatch_core::time::now();
    let exec = ExecutorRegistry::new().with(Arc::new(Replying("ok")));
    let gate = Gatekeeper::new(PolicyConfig::default());
    let req = ActionRequest::new(ActionClass::SendMessage, "reserve stock");
    let make = |origin: &str| NewApproval {
        turn_id: String::new(),
        idempotency_key: "connector:stock:reserve:qty200".into(),
        kind: "connector_call".into(),
        class: ActionClass::SendMessage,
        title: "reserve stock".into(),
        preview: "qty=200".into(),
        payload: json!({"qty": 200}),
        reasons: vec![],
        origin: origin.into(),
        ttl: chrono::Duration::hours(1),
    };

    // (a) Plan A first, then standalone chat B.
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO plans(id,task,goal,status,version,created_at,updated_at,approved_hash) \
             VALUES('p_a','t','g','approved',1,?1,?1,'h1')",
            hatch_store::params![hatch_core::time::to_rfc3339(&now)],
        )
        .unwrap();
    let q = ApprovalQueue::new(&db);
    let claims = hatch_policy::StepClaims::new(&db);
    claims
        .claim("plan:p_a", 1, &["s1".into()], "exec_a", "d", "plan:p_a", &now)
        .unwrap();
    let RouteOutcome::Queued { id: plan_id, .. } = route_action_after_review(
        &db,
        &gate,
        &exec,
        &req,
        make("plan:p_a:v1"),
        &now,
        None,
        None,
        Some("exec_a"),
    )
    .unwrap()
    else {
        panic!("expected queued plan approval");
    };
    let RouteOutcome::Queued {
        id: chat_id,
        existed,
        ..
    } = route_action(&db, &gate, &exec, &req, make("chat:b"), &now).unwrap()
    else {
        panic!("expected queued chat approval");
    };
    assert!(!existed);
    assert_ne!(plan_id, chat_id);
    claims.advance("plan:p_a", 1, 2, &[], &now).unwrap();
    assert_eq!(q.get(&plan_id).unwrap().status, ApprovalStatus::Invalidated);
    assert_eq!(q.get(&chat_id).unwrap().status, ApprovalStatus::Pending);

    // (b) Standalone chat A first, then standalone chat B.
    let db2 = Db::open_in_memory().unwrap();
    let q2 = ApprovalQueue::new(&db2);
    let RouteOutcome::Queued { id: a_id, .. } =
        route_action(&db2, &gate, &exec, &req, make("chat:a"), &now).unwrap()
    else {
        panic!("expected queued chat A approval");
    };
    let RouteOutcome::Queued {
        id: b_id,
        existed,
        ..
    } = route_action(&db2, &gate, &exec, &req, make("chat:b"), &now).unwrap()
    else {
        panic!("expected queued chat B approval");
    };
    assert!(!existed);
    assert_ne!(a_id, b_id);
    // Eleventh audit P0-2: superseding A's approval must not shift B's key
    // when B retries its own operation.
    q2.supersede(&a_id, "apr_replacement", &now).unwrap();
    assert_eq!(q2.get(&a_id).unwrap().status, ApprovalStatus::Invalidated);
    assert_eq!(q2.get(&b_id).unwrap().status, ApprovalStatus::Pending);
    let RouteOutcome::Queued {
        id: b_retry_id,
        existed: b_retry_existed,
        ..
    } = route_action(&db2, &gate, &exec, &req, make("chat:b"), &now).unwrap()
    else {
        panic!("expected queued chat B retry");
    };
    assert!(b_retry_existed, "B retry must find its existing approval");
    assert_eq!(b_retry_id, b_id, "A's release must not change B's approval id");

    // (c) Same origin replaying an unknown standalone approval under a bound plan.
    let db3 = Db::open_in_memory().unwrap();
    db3.conn()
        .execute(
            "INSERT INTO plans(id,task,goal,status,version,created_at,updated_at,approved_hash) \
             VALUES('p_c','t','g','approved',1,?1,?1,'h1')",
            hatch_store::params![hatch_core::time::to_rfc3339(&now)],
        )
        .unwrap();
    let q3 = ApprovalQueue::new(&db3);
    let RouteOutcome::Queued { id: orig_id, .. } =
        route_action(&db3, &gate, &exec, &req, make("chat:same"), &now).unwrap()
    else {
        panic!("expected queued original approval");
    };
    q3.decide(&orig_id, true, "ok", &now).unwrap();
    q3.mark_needs_review(&orig_id, "timeout", &now).unwrap();
    let claims3 = hatch_policy::StepClaims::new(&db3);
    claims3
        .claim("plan:p_c", 1, &["s1".into()], "exec_c", "d", "chat:same", &now)
        .unwrap();
    // Twelfth audit P0-2: whether the step is that standalone action or a
    // new one is not decided for the user. Neither reused nor duplicated.
    let replay = route_action_after_review(
        &db3,
        &gate,
        &exec,
        &req,
        make("chat:same"),
        &now,
        None,
        None,
        Some("exec_c"),
    );
    assert!(
        matches!(&replay, Err(RoutingError::Unclear(a)) if a.id == orig_id),
        "replay under bound plan must neither reuse nor duplicate the unknown approval: {replay:?}"
    );
    assert_eq!(q3.list(None).unwrap().len(), 1);
    assert_eq!(q3.get(&orig_id).unwrap().status, ApprovalStatus::NeedsReview);
}

/// Twelfth audit P0-2: one origin, one action, several operations. The
/// origin, the arguments and the payload never decide alone that two calls
/// are one operation: only the same plan step, or the same turn, does.
/// Anything else is neither reused nor written again until the model names
/// the existing approval to declare a separate operation.
mod operations_of_one_origin {
    use super::*;
    use crate::operation::SEPARATE_FROM_ARG;

    const ORIGIN: &str = "chat:s1";

    fn plan_row(db: &Db, id: &str, now: &Timestamp) {
        db.conn()
            .execute(
                "INSERT INTO plans(id,task,goal,status,version,created_at,updated_at,approved_hash) \
                 VALUES(?1,'t','g','approved',1,?2,?2,'h1')",
                hatch_store::params![id, hatch_core::time::to_rfc3339(now)],
            )
            .unwrap();
    }

    /// Propose "reserve 200 units" from `ORIGIN` in `turn`, as plan step
    /// execution `step` when given, declaring `separate` when given.
    fn reserve(
        db: &Db,
        turn: &str,
        step: Option<&str>,
        separate: Option<&str>,
    ) -> std::result::Result<RouteOutcome, RoutingError> {
        let exec = ExecutorRegistry::new().with(Arc::new(Replying("ok")));
        let gate = Gatekeeper::new(PolicyConfig::default());
        let req = ActionRequest::new(ActionClass::SendMessage, "reserve stock");
        let approval = NewApproval {
            turn_id: turn.into(),
            idempotency_key: "inventory:reserve:qty200".into(),
            kind: "connector_call".into(),
            class: ActionClass::SendMessage,
            title: "reserve stock".into(),
            preview: "qty=200".into(),
            payload: json!({"qty": 200}),
            reasons: vec![],
            origin: ORIGIN.into(),
            ttl: chrono::Duration::hours(1),
        };
        route_operation(
            db,
            &gate,
            &exec,
            &req,
            approval,
            &hatch_core::time::now(),
            None,
            None,
            step,
            separate,
        )
    }

    fn queued(outcome: std::result::Result<RouteOutcome, RoutingError>) -> (String, bool) {
        match outcome {
            Ok(RouteOutcome::Queued { id, existed, .. }) => (id, existed),
            other => panic!("expected a queued approval, got {other:?}"),
        }
    }

    fn unclear(outcome: std::result::Result<RouteOutcome, RoutingError>) -> String {
        match outcome {
            Err(RoutingError::Unclear(existing)) => existing.id,
            other => panic!("expected an unclear operation, got {other:?}"),
        }
    }

    #[test]
    fn the_same_turn_proposing_again_is_the_same_operation() {
        let db = Db::open_in_memory().unwrap();
        let (first, _) = queued(reserve(&db, "turn-1", None, None));
        let (again, existed) = queued(reserve(&db, "turn-1", None, None));
        assert_eq!(again, first);
        assert!(existed);
    }

    #[test]
    fn another_turn_is_neither_reused_nor_written_again() {
        let db = Db::open_in_memory().unwrap();
        let (first, _) = queued(reserve(&db, "turn-1", None, None));
        assert_eq!(unclear(reserve(&db, "turn-2", None, None)), first);
        assert_eq!(ApprovalQueue::new(&db).list(None).unwrap().len(), 1);
        // The reply names the holder and how to declare a separate one.
        let existing = ApprovalQueue::new(&db).get(&first).unwrap();
        let waiting = hatch_policy::ActionEffect::Waiting;
        let reply = unclear_operation(&existing, waiting, true).content;
        assert!(reply.starts_with("ERROR: [unclear_operation]"), "{reply}");
        assert!(reply.contains(&first) && reply.contains(SEPARATE_FROM_ARG), "{reply}");
        // With the protocol off, the reply never teaches the marker.
        let reply = unclear_operation(&existing, waiting, false).content;
        assert!(reply.contains(&first) && !reply.contains(SEPARATE_FROM_ARG), "{reply}");
        // An unknown outcome is reconciled first, whatever the protocol.
        let uncertain = hatch_policy::ActionEffect::Uncertain;
        let reply = unclear_operation(&existing, uncertain, true).content;
        assert!(reply.contains(&first) && !reply.contains(SEPARATE_FROM_ARG), "{reply}");
        assert!(reply.contains("hatch approvals show"), "{reply}");
    }

    #[test]
    fn a_declared_separate_operation_gets_its_own_approval_once() {
        let db = Db::open_in_memory().unwrap();
        let (first, _) = queued(reserve(&db, "turn-1", None, None));
        let (second, existed) = queued(reserve(&db, "turn-2", None, Some(first.as_str())));
        assert_ne!(second, first);
        assert!(!existed);
        // Retried within its turn, the declared operation is itself again.
        let (retry, existed) = queued(reserve(&db, "turn-2", None, Some(first.as_str())));
        assert_eq!((retry.as_str(), existed), (second.as_str(), true));
        // A third, in a later turn, is declared again and is a third.
        let (third, _) = queued(reserve(&db, "turn-3", None, Some(first.as_str())));
        assert!(third != first && third != second);
        let q = ApprovalQueue::new(&db);
        assert_eq!(q.list(Some(ApprovalStatus::Pending)).unwrap().len(), 3);
    }

    #[test]
    fn a_declaration_naming_another_origins_or_actions_approval_is_ignored() {
        let db = Db::open_in_memory().unwrap();
        let (first, _) = queued(reserve(&db, "turn-1", None, None));
        let gate = Gatekeeper::new(PolicyConfig::default());
        let exec = ExecutorRegistry::new().with(Arc::new(Replying("ok")));
        let other = |origin: &str, key: &str| NewApproval {
            turn_id: "turn-x".into(),
            idempotency_key: key.into(),
            kind: "connector_call".into(),
            class: ActionClass::SendMessage,
            title: "other".into(),
            preview: "other".into(),
            payload: json!({"qty": 1}),
            reasons: vec![],
            origin: origin.into(),
            ttl: chrono::Duration::hours(1),
        };
        let req = ActionRequest::new(ActionClass::SendMessage, "other");
        let now = hatch_core::time::now();
        let foreign = route_action(&db, &gate, &exec, &req, other("chat:s2", "inventory:reserve:qty200"), &now).unwrap();
        let unrelated = route_action(&db, &gate, &exec, &req, other(ORIGIN, "inventory:reserve:qty1"), &now).unwrap();
        for named in [foreign, unrelated] {
            let id = match named {
                RouteOutcome::Queued { id, .. } => id,
                other => panic!("{other:?}"),
            };
            assert_eq!(unclear(reserve(&db, "turn-2", None, Some(id.as_str()))), first);
        }
        assert_eq!(unclear(reserve(&db, "turn-2", None, Some("apr_missing"))), first);
    }

    /// Write cell A1 from `ORIGIN` in `turn`: a class the default policy
    /// runs without asking, so only the declaration can hold it back.
    fn write_cell(
        db: &Db,
        turn: &str,
        separate: Option<&str>,
    ) -> std::result::Result<RouteOutcome, RoutingError> {
        let exec = ExecutorRegistry::new().with(Arc::new(Replying("ok")));
        let gate = Gatekeeper::new(PolicyConfig::default());
        let req = ActionRequest::new(ActionClass::WriteFile, "write a cell");
        let approval = NewApproval {
            turn_id: turn.into(),
            idempotency_key: "cell:A1".into(),
            kind: "stub_reply".into(),
            class: ActionClass::WriteFile,
            title: "write a cell".into(),
            preview: "A1".into(),
            payload: json!({"cell": "A1"}),
            reasons: vec![],
            origin: ORIGIN.into(),
            ttl: chrono::Duration::hours(1),
        };
        route_operation(
            db,
            &gate,
            &exec,
            &req,
            approval,
            &hatch_core::time::now(),
            None,
            None,
            None,
            separate,
        )
    }

    fn executed(outcome: std::result::Result<RouteOutcome, RoutingError>) -> String {
        match outcome {
            Ok(RouteOutcome::Executed { id, .. }) => id,
            other => panic!("expected an executed approval, got {other:?}"),
        }
    }

    /// Thirteenth audit P0-2.2: a declaration is the model's word, never an
    /// authorization. Under autonomy that would run the action unasked, the
    /// declared operation still waits for the user, and says why.
    #[test]
    fn a_declared_operation_always_waits_for_the_user() {
        let db = Db::open_in_memory().unwrap();
        let first = executed(write_cell(&db, "turn-1", None));
        let (second, existed) = queued(write_cell(&db, "turn-2", Some(first.as_str())));
        assert!(!existed);
        let q = ApprovalQueue::new(&db);
        let declared = q.get(&second).unwrap();
        assert_eq!(declared.status, ApprovalStatus::Pending);
        assert!(declared.preview.contains(&first), "{}", declared.preview);
        assert!(declared.reasons.iter().any(|r| r.contains(&first)), "{:?}", declared.reasons);
        assert_eq!(q.list(Some(ApprovalStatus::Executed)).unwrap().len(), 1);
    }

    /// Thirteenth audit P0-2.2: while any attempt at the action has an
    /// outcome nobody knows, no declaration opens another one, whichever
    /// approval of the action it names.
    #[test]
    fn no_operation_is_declared_while_an_attempt_is_unsettled() {
        let now = hatch_core::time::now();
        // The named approval itself is unknown, or approved and running.
        for unsettle in ["needs_review", "approved"] {
            let db = Db::open_in_memory().unwrap();
            let q = ApprovalQueue::new(&db);
            let first = match unsettle {
                "needs_review" => {
                    let id = executed(write_cell(&db, "turn-1", None));
                    q.mark_needs_review(&id, "timed out mid-write", &now).unwrap();
                    id
                }
                _ => {
                    let (id, _) = queued(reserve(&db, "turn-1", None, None));
                    q.decide(&id, true, "ok", &now).unwrap();
                    id
                }
            };
            let named = if unsettle == "needs_review" {
                unclear(write_cell(&db, "turn-2", Some(first.as_str())))
            } else {
                unclear(reserve(&db, "turn-2", None, Some(first.as_str())))
            };
            assert_eq!(named, first, "{unsettle}");
            assert_eq!(q.list(None).unwrap().len(), 1, "{unsettle}");
        }
        // Another attempt of the same action is unknown, not the one named.
        let db = Db::open_in_memory().unwrap();
        let q = ApprovalQueue::new(&db);
        let first = executed(write_cell(&db, "turn-1", None));
        let (second, _) = queued(write_cell(&db, "turn-2", Some(first.as_str())));
        q.decide(&second, true, "ok", &now).unwrap();
        q.mark_needs_review(&second, "timed out mid-write", &now).unwrap();
        assert_eq!(unclear(write_cell(&db, "turn-3", Some(first.as_str()))), second);
        assert_eq!(q.list(None).unwrap().len(), 2);
    }

    #[test]
    fn a_plan_step_and_a_standalone_proposal_are_never_one_approval() {
        let now = hatch_core::time::now();
        for plan_first in [true, false] {
            let db = Db::open_in_memory().unwrap();
            plan_row(&db, "p1", &now);
            let claims = hatch_policy::StepClaims::new(&db);
            claims
                .claim("plan:p1", 1, &["s1".into()], "exec_1", "d", ORIGIN, &now)
                .unwrap();
            let (first, second) = if plan_first {
                let (planned, _) = queued(reserve(&db, "turn-1", Some("exec_1"), None));
                assert_eq!(unclear(reserve(&db, "turn-2", None, None)), planned);
                let (chat, _) = queued(reserve(&db, "turn-2", None, Some(planned.as_str())));
                (planned, chat)
            } else {
                let (chat, _) = queued(reserve(&db, "turn-1", None, None));
                assert_eq!(unclear(reserve(&db, "turn-2", Some("exec_1"), None)), chat);
                let (planned, _) = queued(reserve(&db, "turn-2", Some("exec_1"), Some(chat.as_str())));
                (chat, planned)
            };
            assert_ne!(first, second, "plan_first={plan_first}");
            let (planned, chat) = if plan_first { (first, second) } else { (second, first) };
            assert_eq!(claims.for_approval(&planned).unwrap().unwrap().step_id, "s1");
            assert!(claims.for_approval(&chat).unwrap().is_none());
            // Replanning voids the step's approval only.
            claims.advance("plan:p1", 1, 2, &[], &now).unwrap();
            let q = ApprovalQueue::new(&db);
            assert_eq!(q.get(&planned).unwrap().status, ApprovalStatus::Invalidated);
            assert_eq!(q.get(&chat).unwrap().status, ApprovalStatus::Pending, "plan_first={plan_first}");
        }
    }
}
