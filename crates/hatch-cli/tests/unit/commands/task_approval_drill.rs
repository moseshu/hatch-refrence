//! Approval fault-injection drills for the M1 worker (task 4):
//! approve twice, approve-then-crash, orphaned approvals, external
//! writes, expired approvals, and version-bump invalidation. Every
//! drill runs on the scripted meeting-brief world; sends are never
//! real (the brief only writes a file, behind an approval).
//!
//! Under ActNotify the artifact write executes at once (a0d32b4):
//! the first run completes the task, and the executed approval
//! lives in the queue alone — the dispatch path only records
//! Pending/Approved approvals on the step, so the step carries no
//! approval id. The drills below assert the duplicate, crash,
//! orphan and tamper behavior of that completed-first-run flow.
//! The expiry drill moved to the invite world's still-Draft plan
//! approval (72h TTL).

#![cfg(test)]

use super::task_steps::artifact_origin;
use super::task_worker::{run_worker, KillPoint, WorkerOpts, WorkerReport};
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_eval::World;
use hatch_plan::{latest_plan_approval, PlanStore};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_store::{params, Db};
use hatch_tasks::{EventLog, TaskStatus, TaskStore, UnitStore};
use hatch_tools::{execute_approved, CheckpointStore, ExecutorRegistry, WriteFileExecutor};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;

fn world_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/meeting-brief")
}

fn setup() -> (Arc<Db>, PathBuf, TempDir, Timestamp) {
    let db = Arc::new(Db::open_in_memory().unwrap());
    let dir = world_dir();
    let world = World::load(&dir).unwrap();
    let now = parse_rfc3339(&world.persona.now).unwrap();
    (db, dir, TempDir::new().unwrap(), now)
}

fn opts(task_id: Option<String>, now: Timestamp) -> WorkerOpts {
    WorkerOpts {
        task_id,
        kind: Some("meeting-brief".into()),
        lease_ttl_secs: 1,
        now_override: Some(now),
        kill: KillPoint::None,
        router: None,
        router_error: None,
        app: None,
        max_model_calls: None,
    }
}

fn invite_opts(task_id: Option<String>, now: Timestamp) -> WorkerOpts {
    WorkerOpts {
        task_id,
        kind: Some("meeting-invite".into()),
        lease_ttl_secs: 1,
        now_override: Some(now),
        kill: KillPoint::None,
        router: None,
        router_error: None,
        app: None,
        max_model_calls: None,
    }
}

/// The executed `write_file` approval for this task's artifact
/// origin (the step records no approval id under ActNotify, so the
/// queue is the source of truth).
fn executed_write_approval_id(db: &Db, task_id: &str) -> String {
    let version = TaskStore::new(db)
        .get(task_id)
        .unwrap()
        .unwrap()
        .plan_version;
    let origin = artifact_origin(task_id, version);
    let found: Vec<_> = ApprovalQueue::new(db)
        .list(None)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == "write_file" && a.origin == origin)
        .collect();
    assert_eq!(found.len(), 1, "应恰好一个写入审批，实际 {:?}", found);
    assert_eq!(found[0].status, ApprovalStatus::Executed);
    found[0].id.clone()
}

/// How many `write_file` approvals exist for one origin (a second
/// dispatch would show up here as a second row).
fn count_write_approvals(db: &Db, origin: &str) -> i64 {
    db.conn()
        .query_row(
            "SELECT COUNT(*) FROM approvals WHERE origin = ?1 AND kind = 'write_file'",
            params![origin],
            |r| r.get(0),
        )
        .unwrap()
}

/// The artifact origin for this task at its current plan version —
/// the same function the worker uses, so the count can't drift from
/// the production origin (task 5 versions the origin).
fn artifact_origin_for(db: &Db, task_id: &str) -> String {
    let version = TaskStore::new(db)
        .get(task_id)
        .unwrap()
        .unwrap()
        .plan_version;
    artifact_origin(task_id, version)
}

/// Run a fresh brief task to completion: under ActNotify the
/// artifact write executes at once, so one run finishes all three
/// steps and writes the brief — nothing blocks.
fn run_completed(db: &Arc<Db>, dir: &Path, out: &TempDir, now: Timestamp) -> WorkerReport {
    let report = run_worker(db, dir, out.path(), opts(None, now)).unwrap();
    assert!(report.blocked.is_none(), "不应在审批上暂停");
    assert_eq!(report.steps_done, 3, "triage + gather + artifact 一次跑完");
    assert!(out.path().join("brief-v1.md").exists(), "简报应在同一轮写出");
    report
}

fn step_done_count(db: &Db, task_id: &str, step_id: &str) -> usize {
    EventLog::new(db)
        .events_since(task_id, 0, 1000)
        .unwrap()
        .iter()
        .filter(|e| e.kind == "step_done" && e.step_id == step_id)
        .count()
}

#[test]
fn duplicate_approval_executes_once() {
    let (db, dir, out, now) = setup();
    let first = run_completed(&db, &dir, &out, now);
    let id = executed_write_approval_id(&db, &first.task_id);
    // Decide twice: both are refused — the approval already executed.
    let q = ApprovalQueue::new(&db);
    assert!(
        q.decide(&id, true, "first", &now).is_err(),
        "已执行的审批不得再决定"
    );
    assert!(
        q.decide(&id, false, "second", &now).is_err(),
        "已执行的审批不得再决定"
    );
    // Execute twice: both are refused, not re-run.
    let exec = ExecutorRegistry::new().with(Arc::new(WriteFileExecutor));
    assert!(
        execute_approved(&db, &exec, &id, &now).is_err(),
        "已执行的审批不得再执行"
    );
    // Resume: the worker reads the ledger and finishes from the
    // breakpoint — one file, one step_done, and the artifact step
    // carries its receipt; no second approval is queued.
    let report = run_worker(
        &db,
        &dir,
        out.path(),
        opts(Some(first.task_id.clone()), now),
    )
    .unwrap();
    assert_eq!(report.steps_done, 3);
    assert!(report.blocked.is_none());
    assert!(out.path().join("brief-v1.md").exists());
    assert_eq!(step_done_count(&db, &first.task_id, "artifact"), 1);
    let step = UnitStore::new(&db)
        .get_step(&first.task_id, "artifact")
        .unwrap()
        .unwrap();
    assert!(!step.receipt_id.is_empty(), "artifact 步骤应记录回执");
    let task = TaskStore::new(&db).get(&first.task_id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Done);
    assert_eq!(
        count_write_approvals(&db, &artifact_origin_for(&db, &first.task_id)),
        1,
        "不得再排一个审批"
    );
}

#[test]
fn approve_then_crash_resumes_from_ledger() {
    let (db, dir, out, now) = setup();
    let first = run_completed(&db, &dir, &out, now);
    let path = out.path().join("brief-v1.md");
    let before = std::fs::read_to_string(&path).unwrap();
    let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();
    // The approve-then-crash window is gone: execution and
    // completion are atomic in one run under ActNotify. A resume
    // after completion still reads from the ledger (not from
    // memory) and never rewrites.
    let report = run_worker(
        &db,
        &dir,
        out.path(),
        opts(Some(first.task_id.clone()), now),
    )
    .unwrap();
    assert_eq!(report.steps_done, 3);
    assert!(report.blocked.is_none());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "恢复不得重写简报"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        mtime_before,
        "恢复不得重写简报"
    );
    assert_eq!(
        count_write_approvals(&db, &artifact_origin_for(&db, &first.task_id)),
        1,
        "恢复不得再排一个审批"
    );
    assert_eq!(step_done_count(&db, &first.task_id, "artifact"), 1);
}

#[test]
fn orphan_approval_is_not_recreated_on_resume() {
    let (db, dir, out, now) = setup();
    let first = run_completed(&db, &dir, &out, now);
    let id = executed_write_approval_id(&db, &first.task_id);
    // Simulate the crash between dispatch and record: the approval
    // exists, but the step never recorded its id. (Under ActNotify
    // the step records nothing at all — the executed approval lives
    // in the queue alone — so clear the link and resume.)
    db.conn()
        .execute(
            "UPDATE task_steps SET approval_id = '' WHERE task_id = ?1 AND step_id = 'artifact'",
            params![first.task_id],
        )
        .unwrap();
    let report = run_worker(
        &db,
        &dir,
        out.path(),
        opts(Some(first.task_id.clone()), now),
    )
    .unwrap();
    assert_eq!(report.steps_done, 3);
    assert!(report.blocked.is_none());
    assert_eq!(
        executed_write_approval_id(&db, &first.task_id),
        id,
        "应复用同一个审批"
    );
    assert_eq!(
        count_write_approvals(&db, &artifact_origin_for(&db, &first.task_id)),
        1,
        "不得再排一个审批"
    );
    assert!(out.path().join("brief-v1.md").exists());
}

#[test]
fn external_write_after_completion_is_not_silently_rewritten() {
    let (db, dir, out, now) = setup();
    let first = run_completed(&db, &dir, &out, now);
    let _id = executed_write_approval_id(&db, &first.task_id);
    // An external actor overwrites the brief after the run
    // completed. The execute → resume window the old drill guarded
    // no longer exists (execution and completion are atomic in one
    // run), so a resume after completion is a no-op: the task stays
    // done and the tampered file is left alone — never silently
    // rewritten, never re-approved. (Post-completion tampering is
    // not re-verified: there is no re-verify for completed tasks.)
    let path = out.path().join("brief-v1.md");
    std::fs::write(&path, "外部篡改的简报\n").unwrap();
    let report = run_worker(
        &db,
        &dir,
        out.path(),
        opts(Some(first.task_id.clone()), now),
    )
    .unwrap();
    assert_eq!(report.steps_done, 3);
    assert!(report.blocked.is_none());
    let task = TaskStore::new(&db).get(&first.task_id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Done);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "外部篡改的简报\n",
        "篡改的文件应原样保留，供人工核查"
    );
    assert_eq!(
        count_write_approvals(&db, &artifact_origin_for(&db, &first.task_id)),
        1,
        "不得自动重复提交"
    );
}

#[test]
fn external_write_cannot_bypass_approval() {
    let (db, dir, out, now) = setup();
    // An external actor pre-writes the brief path before the run:
    // the worker's own dispatched write still lands — with its
    // checkpoint for rollback — and the external file never stands
    // in for it. (The checkpoint stale-write refusal itself is
    // covered at the executor level by `stale_write_is_refused` in
    // hatch-tools: the worker dispatches with no base hash, so the
    // race that used to live in the approval queue is gone.)
    let path = out.path().join("brief-v1.md");
    std::fs::write(&path, "外部预写的简报\n").unwrap();
    let first = run_completed(&db, &dir, &out, now);
    let brief = std::fs::read_to_string(&path).unwrap();
    assert!(
        brief.contains("方案 B"),
        "应为 worker 自己的简报，而非外部预写文件，实际：{brief}"
    );
    assert!(
        !brief.contains("外部预写"),
        "外部预写内容不得残留，实际：{brief}"
    );
    let id = executed_write_approval_id(&db, &first.task_id);
    assert_eq!(
        ApprovalQueue::new(&db).get(&id).unwrap().status,
        ApprovalStatus::Executed
    );
    assert_eq!(
        CheckpointStore::new(&db).list(10).unwrap().len(),
        1,
        "已执行写入应留一个检查点，可回滚"
    );
    assert_eq!(
        count_write_approvals(&db, &artifact_origin_for(&db, &first.task_id)),
        1,
        "不得自动重复提交"
    );
}

#[test]
fn expired_approval_never_executes() {
    let (db, dir, out, now) = setup();
    // The brief world's write approval no longer waits (ActNotify),
    // so the expiry drill moves to the still-Draft plan approval of
    // the meeting-invite world: run 1 blocks on it.
    let first = run_worker(&db, &dir, out.path(), invite_opts(None, now)).unwrap();
    assert!(first.blocked.is_some(), "第一轮应在计划审批上暂停");
    assert_eq!(first.steps_done, 0);
    let plan_id = TaskStore::new(&db)
        .get(&first.task_id)
        .unwrap()
        .unwrap()
        .plan_id;
    let plan = PlanStore::new(&db).get(&plan_id).unwrap().unwrap();
    let entry = latest_plan_approval(&db, &plan).unwrap().unwrap();
    // The plan approval lives 72h; deciding 73h later expires it.
    let later = now + chrono::Duration::hours(73);
    let q = ApprovalQueue::new(&db);
    assert_eq!(
        q.decide(&entry.id, true, "late approve", &later).unwrap(),
        ApprovalStatus::Expired,
        "过期的审批应标记 expired，而非 approved"
    );
    assert_eq!(q.get(&entry.id).unwrap().status, ApprovalStatus::Expired);
    let result = run_worker(
        &db,
        &dir,
        out.path(),
        invite_opts(Some(first.task_id.clone()), later),
    );
    assert!(result.is_err(), "过期审批不得触发新动作");
    let task = TaskStore::new(&db).get(&first.task_id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert!(
        task.error.contains("expired"),
        "失败原因须说明审批已过期，实际 {}",
        task.error
    );
    let mails: Vec<_> = std::fs::read_dir(out.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".eml"))
        .collect();
    assert!(mails.is_empty(), "过期审批不得发邮件");
}
