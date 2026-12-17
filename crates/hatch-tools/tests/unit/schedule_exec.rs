use super::*;
use crate::builtin::schedule::CreateJobPayload;
use hatch_core::time::now as now_ts;
use hatch_store::Db;
use serde_json::json;

fn exec_ctx<'a>(db: &'a Db) -> ExecContext<'a> {
    ExecContext {
        db,
        now: now_ts(),
        approval_id: "a1",
        origin: "test",
        cancel: None,
    }
}

fn payload(recurring: bool) -> Value {
    serde_json::to_value(CreateJobPayload {
        name: "remind".into(),
        kind: PROMPT_KIND.into(),
        schedule: "daily 09:00".into(),
        prompt: "提醒我喝水".into(),
        recurring,
        params: json!({}),
        scope: vec![],
        delivery: String::new(),
        done_condition: String::new(),
        tz: "Asia/Shanghai".into(),
    })
    .unwrap()
}

#[test]
fn create_executor_stores_job_and_verifies() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    let receipt = exec.execute(&payload(true), &ctx).unwrap();
    assert!(receipt.contains("remind"), "{receipt}");
    let job = JobStore::new(&db).find("remind").unwrap().unwrap();
    assert_eq!(job.params["prompt"], "提醒我喝水");
    assert!(job.next_run_at.is_some());
    let check = exec.verify(&payload(true), &receipt, &ctx).unwrap();
    assert_eq!(check.verdict, crate::verification::Verdict::Pass);
    // Duplicate name is rejected by the store.
    assert!(exec.execute(&payload(true), &ctx).is_err());
}

#[test]
fn create_executor_rejects_unregistered_kind() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec!["daily_brief".into()]);
    let err = exec.execute(&payload(true), &ctx).unwrap_err();
    assert!(err.to_string().contains("not registered"), "{err}");
}

#[test]
fn non_recurring_becomes_a_single_firing() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    exec.execute(&payload(false), &ctx).unwrap();
    let job = JobStore::new(&db).find("remind").unwrap().unwrap();
    assert!(
        matches!(job.schedule, Schedule::Once { .. }),
        "{}",
        job.schedule
    );
    assert_eq!(
        job.next_run_at,
        job.schedule
            .next_after(&ctx.now, &ctx.now, &"Asia/Shanghai".parse().unwrap())
    );
}

/// RED (review round 2, P2): `every 60m` and `every 1h` are the
/// same schedule — the store parses it and its Display writes
/// `every 1h`. Verification must compare the canonical form, or
/// a legal definition fails read-back for spelling alone.
#[test]
fn create_verify_accepts_equivalent_interval_spelling() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    let mut p = payload(true);
    p["schedule"] = json!("every 60m");
    let receipt = exec.execute(&p, &ctx).unwrap();
    let job = JobStore::new(&db).find("remind").unwrap().unwrap();
    assert_eq!(job.schedule.to_string(), "every 1h", "stored form");
    let check = exec.verify(&p, &receipt, &ctx).unwrap();
    assert_eq!(
        check.verdict,
        crate::verification::Verdict::Pass,
        "every 60m is the same schedule as the stored every 1h: {check:?}"
    );
    // The canonical spelling verifies against the same job too.
    let mut p2 = payload(true);
    p2["schedule"] = json!("every 1h");
    let check = exec.verify(&p2, &receipt, &ctx).unwrap();
    assert_eq!(
        check.verdict,
        crate::verification::Verdict::Pass,
        "every 1h must verify the same job: {check:?}"
    );
    // But a genuinely different interval still fails.
    let mut p3 = payload(true);
    p3["schedule"] = json!("every 90m");
    let check = exec.verify(&p3, &receipt, &ctx).unwrap();
    assert_eq!(
        check.verdict,
        crate::verification::Verdict::Fail,
        "every 90m is a different schedule: {check:?}"
    );
}

/// RED (review round 2, P2): a job name containing a full-width
/// open paren must still verify. The receipt is
/// `…<name>（<id>，<schedule>）…`; reading the id after the
/// FIRST paren takes the name's paren instead ("研发）" for
/// "周报（研发）") and verification degrades to Ambiguous for a
/// job that was created fine.
#[test]
fn create_verify_accepts_full_width_parens_in_name() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    for name in ["周报（研发）", "例会（job_999）"] {
        let mut p = payload(true);
        p["name"] = json!(name);
        let receipt = exec.execute(&p, &ctx).unwrap();
        let check = exec.verify(&p, &receipt, &ctx).unwrap();
        assert_eq!(
            check.verdict,
            crate::verification::Verdict::Pass,
            "name {name} must verify, not Ambiguous: {check:?}"
        );
    }
}

/// RED (review round 2, P2): `next_run_at` is derived state that
/// advances as the schedule fires — it is not part of the
/// approved definition. Verifying long after creation, when the
/// job has fired repeatedly, must not fail on the moved
/// timestamp.
#[test]
fn create_verify_ignores_next_run_at_after_firing() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    let mut p = payload(true);
    p["schedule"] = json!("every 5m");
    let receipt = exec.execute(&p, &ctx).unwrap();
    let later = ExecContext {
        db: &db,
        now: ctx.now + chrono::Duration::hours(2),
        approval_id: "a1",
        origin: "test",
        cancel: None,
    };
    let check = exec.verify(&p, &receipt, &later).unwrap();
    assert_eq!(
        check.verdict,
        crate::verification::Verdict::Pass,
        "firing must not move the definition check: {check:?}"
    );
}

/// RED (review round 3, P2): a one-shot job whose schedule was
/// rewritten to an absolute `once` firing at creation must
/// verify against the creation time, not the verify time.
/// `every 5m` created at 10:00 fires once at 10:05; verifying
/// at 10:01 recomputes 10:06 and fails a correct creation.
#[test]
fn non_recurring_verify_uses_creation_time_not_verify_time() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    let mut p = payload(false);
    p["schedule"] = json!("every 5m");
    let receipt = exec.execute(&p, &ctx).unwrap();
    let job = JobStore::new(&db).find("remind").unwrap().unwrap();
    assert!(
        matches!(job.schedule, Schedule::Once { .. }),
        "{}",
        job.schedule
    );
    // One minute later the stored once-firing has not moved,
    // so verification must still pass.
    let later = ExecContext {
        db: &db,
        now: ctx.now + chrono::Duration::minutes(1),
        approval_id: "a1",
        origin: "test",
        cancel: None,
    };
    let check = exec.verify(&p, &receipt, &later).unwrap();
    assert_eq!(
        check.verdict,
        crate::verification::Verdict::Pass,
        "one-shot read-back must anchor on creation time: {check:?}"
    );
}

#[test]
fn delete_executor_removes_and_verifies() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let create = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    create.execute(&payload(true), &ctx).unwrap();
    let delete = DeleteJobExecutor;
    // The approval-time payload binds the job id (see
    // delete_approval_payload); a bare name no longer executes.
    let p = delete_approval_payload(&db, "remind");
    let receipt = delete.execute(&p, &ctx).unwrap();
    assert!(receipt.contains("已删除"), "{receipt}");
    assert!(JobStore::new(&db).find("remind").unwrap().is_none());
    let check = delete.verify(&p, &receipt, &ctx).unwrap();
    assert_eq!(check.verdict, crate::verification::Verdict::Pass);
    // Deleting again errors instead of silently succeeding.
    assert!(delete.execute(&p, &ctx).is_err());
    // An unbound payload (job missing at approval time) never
    // deletes by bare name.
    let unbound = json!({"job": "remind", "job_id": ""});
    assert!(delete.execute(&unbound, &ctx).is_err());
}

/// RED (issue 1): verification must compare the stored job against
/// the approved schedule/content/scope, not just the name. A job
/// with the same name but a different schedule and prompt must
/// fail verification.
#[test]
fn create_verify_fails_when_same_name_job_differs() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    let receipt = exec.execute(&payload(true), &ctx).unwrap();
    let mut other = payload(true);
    other["schedule"] = json!("daily 10:00");
    other["prompt"] = json!("提醒我运动");
    other["scope"] = json!(["send_message"]);
    let check = exec.verify(&other, &receipt, &ctx).unwrap();
    assert_eq!(
        check.verdict,
        crate::verification::Verdict::Fail,
        "same name, different schedule/prompt/scope must not verify: {check:?}"
    );
}

/// RED (issue 1): a read fault is Ambiguous, while a job that is
/// genuinely gone is Fail — a fault must never read as a pass or
/// as a confirmed absence.
#[test]
fn create_verify_read_fault_is_ambiguous_not_absent() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    let receipt = exec.execute(&payload(true), &ctx).unwrap();
    // Break the read path itself: the store query errors.
    db.conn()
        .execute("DROP TABLE jobs", [])
        .unwrap();
    let check = exec.verify(&payload(true), &receipt, &ctx).unwrap();
    assert_eq!(
        check.verdict,
        crate::verification::Verdict::Ambiguous,
        "read fault must be Ambiguous, never Fail/Pass: {check:?}"
    );
}

#[test]
fn create_verify_missing_job_is_fail_not_ambiguous() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let exec = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    let receipt = exec.execute(&payload(true), &ctx).unwrap();
    let job = JobStore::new(&db).find("remind").unwrap().unwrap();
    JobStore::new(&db).remove(&job.id).unwrap();
    let check = exec.verify(&payload(true), &receipt, &ctx).unwrap();
    assert_eq!(
        check.verdict,
        crate::verification::Verdict::Fail,
        "created job genuinely gone must be Fail: {check:?}"
    );
}

fn delete_approval_payload(db: &Db, job: &str) -> Value {
    use crate::builtin::schedule::ScheduleDelete;
    use crate::tool::{Tool, ToolContext};
    let ctx = ToolContext {
        turn_id: String::new(),
        db,
        now: now_ts(),
        tz: "Asia/Shanghai".parse().unwrap(),
        user_email: "me@example.com".into(),
        user_name: "Tester".into(),
        origin: "test".into(),
        tainted: false,
        call_id: "c1".into(),
        cancel: hatch_core::CancelToken::new(),
        intent_review: None,
    };
    ScheduleDelete
        .to_approval(&json!({"job": job}), &ctx)
        .unwrap()
        .unwrap()
        .payload
}

/// RED (issue 1): the delete approval binds the job id at approval
/// time. If the named job is deleted and a different job reuses
/// the name before execution, executing must fail safely — never
/// delete the replacement.
#[test]
fn delete_bound_to_approval_time_id_survives_name_reuse() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let create = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    create.execute(&payload(true), &ctx).unwrap();
    let approval = delete_approval_payload(&db, "remind");
    // The approved job is deleted and a new job reuses its name.
    let old = JobStore::new(&db).find("remind").unwrap().unwrap();
    JobStore::new(&db).remove(&old.id).unwrap();
    let mut other = payload(true);
    other["prompt"] = json!("提醒我运动");
    create.execute(&other, &ctx).unwrap();
    let delete = DeleteJobExecutor;
    let err = delete
        .execute(&approval, &ctx)
        .expect_err("executing a stale delete must not delete the replacement");
    assert!(
        err.to_string().contains("remind") || err.to_string().contains("job"),
        "{err}"
    );
    let replacement = JobStore::new(&db).find("remind").unwrap().unwrap();
    assert_eq!(replacement.params["prompt"], "提醒我运动");
    assert_ne!(replacement.id, old.id);
}

/// RED (issue 1): delete verification is bound to the approved id,
/// not the name — after the approved job is gone, a replacement
/// reusing the name must not flip the verdict to Fail.
#[test]
fn delete_verify_is_bound_to_id_not_name() {
    let db = Db::open_in_memory().unwrap();
    let ctx = exec_ctx(&db);
    let create = CreateJobExecutor::new(vec![PROMPT_KIND.into()]);
    create.execute(&payload(true), &ctx).unwrap();
    let approval = delete_approval_payload(&db, "remind");
    let delete = DeleteJobExecutor;
    let receipt = delete.execute(&approval, &ctx).unwrap();
    let mut other = payload(true);
    other["prompt"] = json!("提醒我运动");
    create.execute(&other, &ctx).unwrap();
    let check = delete.verify(&approval, &receipt, &ctx).unwrap();
    assert_eq!(
        check.verdict,
        crate::verification::Verdict::Pass,
        "approved job is gone; a same-name replacement must not fail verification: {check:?}"
    );
}
