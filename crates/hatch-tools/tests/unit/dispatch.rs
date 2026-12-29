use super::*;
use crate::builtin::{add_general_tools, default_registry, GeneralTools};
use crate::executors::{ActionExecutor, ExecContext};
use crate::workspace::Workspace;
use hatch_policy::{ActionClass, NewGrant, PolicyConfig};
use serde_json::{json, Value};
use std::sync::Arc;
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

/// A shell executor that records execution without running anything.
struct StubShellExec;

impl ActionExecutor for StubShellExec {
    fn write_target(&self, payload: &Value) -> crate::WriteTarget {
        crate::WriteTarget::at(&["workspace"], payload.clone())
    }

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

/// Replies with a fixed text, the way a third-party tool reports back.
struct Replying(&'static str);

impl ActionExecutor for Replying {
    fn write_target(&self, payload: &Value) -> crate::WriteTarget {
        crate::WriteTarget::at(&["replying"], payload.clone())
    }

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
            false,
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
            false,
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
