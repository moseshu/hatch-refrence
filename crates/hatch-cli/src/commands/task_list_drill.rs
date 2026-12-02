//! Drills for task 5 (planning list + control plane): the list
//! projection is one read of the ledger, concurrent edits race on the
//! version, edit-step refuses executed steps, and a gated step can be
//! edited and resumed on a fresh approval. Pause, plan-step edit,
//! and event-replay drills live in `task_pause_drill` (helpers here
//! are shared). Every drill runs on the scripted meeting-brief /
//! meeting-invite worlds; sends are never real (a `FileOutbox` in
//! the test out dir).

#![cfg(test)]

use super::task_edit::edit_step;
use super::task_steps::artifact_origin;
use super::task_view::{detail, list_summaries};
use super::task_worker::{run_worker, KillPoint, WorkerOpts, WorkerReport};
use hatch_connectors::mail::fixture::FileOutbox;
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_eval::World;
use hatch_plan::{latest_plan_approval, PlanApproveExecutor, PlanStatus, PlanStore};
use hatch_policy::{ApprovalQueue, ApprovalStatus};
use hatch_store::Db;
use hatch_tasks::{EventLog, StepEdit, TaskCommands, TaskStatus, TaskStore, UnitStore};
use hatch_tools::{execute_approved, ExecutorRegistry, SendEmailExecutor};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;

fn world_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../eval/worlds/meeting-brief")
}

pub(crate) fn setup() -> (Arc<Db>, PathBuf, TempDir, Timestamp, String) {
    let db = Arc::new(Db::open_in_memory().unwrap());
    let dir = world_dir();
    let world = World::load(&dir).unwrap();
    let now = parse_rfc3339(&world.persona.now).unwrap();
    let account = world.persona.email.clone();
    (db, dir, TempDir::new().unwrap(), now, account)
}

pub(crate) fn opts(task_id: Option<String>, kind: Option<&str>, now: Timestamp, kill: KillPoint) -> WorkerOpts {
    WorkerOpts {
        task_id,
        kind: kind.map(|k| k.to_string()),
        lease_ttl_secs: 1,
        now_override: Some(now),
        kill,
        router: None,
        app: None,
        max_model_calls: None,
    }
}

/// Run a fresh brief task to completion: under ActNotify the
/// artifact write executes at once (a0d32b4), so one run finishes
/// all three steps and writes the brief — nothing blocks.
pub(crate) fn run_completed(db: &Arc<Db>, dir: &Path, out: &TempDir, now: Timestamp) -> WorkerReport {
    let report = run_worker(db, dir, out.path(), opts(None, None, now, KillPoint::None)).unwrap();
    assert!(report.blocked.is_none(), "不应在审批上暂停");
    assert_eq!(report.steps_done, 3, "triage + gather + artifact 一次跑完");
    assert!(out.path().join("brief-v1.md").exists(), "简报应在同一轮写出");
    report
}

/// Run the worker with a kill point: it returns Err (the simulated
/// crash); the task id comes from the open-task list (the killed run
/// is the only open task at that point).
pub(crate) fn run_killed(db: &Arc<Db>, dir: &Path, out: &TempDir, now: Timestamp, kill: KillPoint) -> String {
    let err = run_worker(db, dir, out.path(), opts(None, None, now, kill)).unwrap_err();
    assert!(
        err.to_string().contains("drill: worker terminated"),
        "应为模拟崩溃，实际 {err}"
    );
    TaskStore::new(db).open().unwrap().pop().unwrap().id
}

/// The artifact step's recorded approval id.
pub(crate) fn artifact_approval_id(db: &Db, task_id: &str) -> String {
    UnitStore::new(db)
        .get_step(task_id, "artifact")
        .unwrap()
        .unwrap()
        .approval_id
}

/// Approve the task's plan (the `hatch plan approve` path, in-process).
pub(crate) fn approve_plan(db: &Db, plan_id: &str, now: Timestamp) {
    let plan = PlanStore::new(db).get(plan_id).unwrap().unwrap();
    assert_eq!(plan.status, PlanStatus::PendingApproval);
    let entry = latest_plan_approval(db, &plan)
        .unwrap()
        .expect("计划应有待审批记录");
    let q = ApprovalQueue::new(db);
    let status = q
        .decide(&entry.id, true, "drill approve plan", &now)
        .unwrap();
    assert_eq!(status, ApprovalStatus::Approved);
    let exec = ExecutorRegistry::new().with(Arc::new(PlanApproveExecutor::new("drill")));
    let outcome = execute_approved(db, &exec, &entry.id, &now).unwrap();
    assert!(
        matches!(outcome, hatch_tools::ExecOutcome::Executed(_)),
        "计划审批执行应成功，实际 {outcome:?}"
    );
    let plan = PlanStore::new(db).get(plan_id).unwrap().unwrap();
    assert_eq!(plan.status, PlanStatus::Approved);
}

/// Approve the send-invite approval and execute it through a
/// `FileOutbox` in the test out dir (the `hatch approvals approve`
/// path, in-process). Returns the approval id.
pub(crate) fn approve_send(db: &Db, out: &TempDir, account: &str, task_id: &str, now: Timestamp) -> String {
    let units = UnitStore::new(db);
    let step = units.get_step(task_id, "send-invite").unwrap().unwrap();
    let id = step.approval_id.clone();
    assert!(!id.is_empty(), "send-invite 步骤应已记录审批 id");
    let q = ApprovalQueue::new(db);
    let status = q.decide(&id, true, "drill approve send", &now).unwrap();
    assert_eq!(status, ApprovalStatus::Approved);
    let outbox = Arc::new(FileOutbox::new(out.path(), account).unwrap());
    let exec = ExecutorRegistry::new().with(Arc::new(SendEmailExecutor::new(outbox, account)));
    let outcome = execute_approved(db, &exec, &id, &now).unwrap();
    assert!(
        matches!(outcome, hatch_tools::ExecOutcome::Executed(_)),
        "发送审批执行应成功，实际 {outcome:?}"
    );
    id
}

pub(crate) fn outbox_mails(out: &TempDir) -> Vec<String> {
    std::fs::read_dir(out.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".eml"))
        .collect()
}

/// The list is one projection of the ledger: every task appears
/// exactly once, with its step progress and pending-approval count.
#[test]
fn list_shows_each_task_once_with_progress_and_approvals() {
    let (db, dir, out, now, _) = setup();
    let store = TaskStore::new(&db);
    let b = store
        .create("meeting-brief", "第二份简报", "daemon", "", 3, None, &now)
        .unwrap();
    let c = store
        .create("meeting-invite", "发邀请", "daemon", "", 3, None, &now)
        .unwrap();
    // One brief runs to completion (a fresh task); the other two
    // stay fresh. Under ActNotify the write executes at once, so
    // the finished task carries zero pending approvals.
    let completed = run_completed(&db, &dir, &out, now);
    let a_id = completed.task_id.clone();

    let rows = list_summaries(&db, None, 50).unwrap();
    assert_eq!(rows.len(), 3, "三个任务应各出现一次");
    let ids: HashSet<_> = rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids.len(), 3, "列表不得有重复行");
    assert!(ids.contains(a_id.as_str()) && ids.contains(b.id.as_str()));
    assert!(ids.contains(c.id.as_str()));
    let row_a = rows.iter().find(|r| r.id == a_id).unwrap();
    assert_eq!((row_a.steps_done, row_a.steps_total), (3, 3));
    assert_eq!(row_a.pending_approvals, 0);
    assert_eq!(row_a.plan_version, 1);
    let row_b = rows.iter().find(|r| r.id == b.id).unwrap();
    assert_eq!((row_b.steps_done, row_b.steps_total), (0, 0));
    assert_eq!(row_b.pending_approvals, 0);

    // The status filter reads the same projection.
    assert_eq!(list_summaries(&db, Some(TaskStatus::Blocked), 50).unwrap().len(), 0);
    assert_eq!(list_summaries(&db, Some(TaskStatus::Done), 50).unwrap().len(), 1);

    // The detail is the plan card: steps with expected, no current
    // step (all done), and no linked approvals — under ActNotify the
    // executed write approval is recorded in the queue but never
    // linked to the task or the step (the dispatch path only records
    // Pending/Approved approvals; see the report for the gap).
    let d = detail(&db, &a_id).unwrap();
    assert_eq!(d.status, "done");
    assert_eq!(d.steps.len(), 3);
    assert_eq!(d.current_step, "");
    assert_eq!(d.steps_done, 3);
    assert!(!d.steps[0].expected.is_empty(), "步骤应带 expected");
    assert!(d.approvals.is_empty(), "已执行审批未链接到任务，详情里没有审批行");
    // ...but the queue does hold exactly one executed write approval
    // for this task's artifact origin.
    let queued: Vec<_> = ApprovalQueue::new(&db)
        .list(None)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == "write_file" && a.origin == artifact_origin(&a_id, 1))
        .collect();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].status, ApprovalStatus::Executed);
}

/// Two edits racing on the same expected version: the first wins at
/// the bump, the second is rejected as stale, and the step keeps the
/// first edit's values.
#[test]
fn concurrent_edits_only_one_wins() {
    let (db, dir, out, now, _) = setup();
    let task_id = run_killed(&db, &dir, &out, now, KillPoint::AfterStep("triage"));
    let triage = UnitStore::new(&db).get_step(&task_id, "triage").unwrap().unwrap();
    assert_eq!(
        triage.status,
        hatch_tasks::ExecStatus::Done,
        "triage 已完成，gather 待执行"
    );

    let edit_a = StepEdit {
        title: Some("汇总会议资料（修订 A）".into()),
        expected: Some("资料已汇总（修订 A）".into()),
        ..Default::default()
    };
    let ok = edit_step(&db, &task_id, "gather", 1, &edit_a, "user", &now).unwrap();
    assert!(ok.contains("v1 → v2"), "首次编辑应推进版本，实际 {ok}");
    let edit_b = StepEdit {
        title: Some("汇总会议资料（修订 B）".into()),
        expected: Some("资料已汇总（修订 B）".into()),
        ..Default::default()
    };
    let err = edit_step(&db, &task_id, "gather", 1, &edit_b, "user", &now).unwrap_err();
    assert!(
        err.to_string().contains("v2"),
        "并发的第二次编辑应因版本过期被拒，实际 {err}"
    );
    let step = UnitStore::new(&db).get_step(&task_id, "gather").unwrap().unwrap();
    assert_eq!(step.title, "汇总会议资料（修订 A）");
    assert_eq!(step.expected, "资料已汇总（修订 A）");
    let task = TaskStore::new(&db).get(&task_id).unwrap().unwrap();
    assert_eq!(task.plan_version, 2);
    // The command ledger records one applied and one rejected entry.
    let commands = TaskCommands::new(&db).for_task(&task_id).unwrap();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands.iter().filter(|c| c.status == "applied").count(), 1);
    assert_eq!(commands.iter().filter(|c| c.status == "rejected").count(), 1);
}

/// A done step cannot be rewritten; a pending step can; a running
/// step gated on a still-pending approval can — its side effect has
/// not executed yet.
#[test]
fn edit_executed_step_rejected_and_gated_step_editable() {
    let (db, dir, out, now, _) = setup();
    let task_id = run_killed(&db, &dir, &out, now, KillPoint::AfterStep("triage"));

    let done = edit_step(
        &db,
        &task_id,
        "triage",
        1,
        &StepEdit { title: Some("改已执行步骤".into()), ..Default::default() },
        "user",
        &now,
    )
    .unwrap_err();
    assert!(
        done.to_string().contains("已是 done"),
        "已执行步骤应被拒，实际 {done}"
    );
    let ok = edit_step(
        &db,
        &task_id,
        "gather",
        1,
        &StepEdit { expected: Some("资料已汇总（新版）".into()), ..Default::default() },
        "user",
        &now,
    )
    .unwrap();
    assert!(ok.contains("v1 → v2"), "待执行步骤应可编辑，实际 {ok}");

    // Run on: gather executes, and the artifact write executes at
    // once under ActNotify — the second run completes the task.
    // The clock must advance past the killed run's 1s lease, or the
    // task is still running under a live lease and cannot be taken
    // over.
    let later = now + chrono::Duration::seconds(2);
    let second = run_worker(
        &db,
        &dir,
        out.path(),
        opts(Some(task_id.clone()), None, later, KillPoint::None),
    )
    .unwrap();
    assert_eq!(second.steps_done, 3, "第二轮应跑完三步");
    assert!(second.blocked.is_none(), "第二轮不应再暂停");
    assert!(out.path().join("brief-v1.md").exists(), "简报应在第二轮写出");
    // Under ActNotify the dispatch path only records Pending /
    // Approved approvals, so the executed write leaves no approval
    // id on the step — the approval lives in the queue alone. Find
    // it by origin (the gather edit bumped the task to v2, so the
    // write was dispatched at v2).
    let executed: Vec<_> = ApprovalQueue::new(&db)
        .list(None)
        .unwrap()
        .into_iter()
        .filter(|a| a.kind == "write_file" && a.origin == artifact_origin(&task_id, 2))
        .collect();
    assert_eq!(executed.len(), 1, "应恰好一个已执行写入审批");
    let old_id = executed[0].id.clone();
    assert_eq!(executed[0].status, ApprovalStatus::Executed);

    // The executed artifact step is no longer editable — the task
    // is terminal, so the edit is refused at the task gate before
    // it even reaches the step ("已是 done" is what the step gate
    // says on a live task; triage above already covers that path).
    // The executed approval stays executed (it is not invalidated
    // by the refused edit).
    let done = edit_step(
        &db,
        &task_id,
        "artifact",
        2,
        &StepEdit { title: Some("写简报文件（已修订）".into()), ..Default::default() },
        "user",
        &now,
    )
    .unwrap_err();
    assert!(
        done.to_string().contains("终态"),
        "终态任务的步骤应被拒，实际 {done}"
    );
    assert_eq!(
        ApprovalQueue::new(&db).get(&old_id).unwrap().status,
        ApprovalStatus::Executed,
        "已执行审批不随拒掉的编辑失效"
    );
    assert!(
        artifact_approval_id(&db, &task_id).is_empty(),
        "步骤本就没记录审批引用，拒掉的编辑不得凭空写一个"
    );

    // A step gated on a still-pending approval IS editable — the
    // brief world has none left under ActNotify, so the gated case
    // runs on an invite task: plan approved, send-invite waiting.
    let invite = run_worker(
        &db,
        &dir,
        out.path(),
        opts(None, Some("meeting-invite"), now, KillPoint::None),
    )
    .unwrap();
    assert!(invite.blocked.is_some(), "邀请任务第一轮应在计划审批上暂停");
    assert_eq!(invite.steps_done, 0);
    let invite_id = invite.task_id.clone();
    let plan_id = TaskStore::new(&db)
        .get(&invite_id)
        .unwrap()
        .unwrap()
        .plan_id;
    approve_plan(&db, &plan_id, now);
    let second = run_worker(
        &db,
        &dir,
        out.path(),
        opts(Some(invite_id.clone()), None, now, KillPoint::None),
    )
    .unwrap();
    assert!(second.blocked.is_some(), "第二轮应在发送审批上暂停");
    assert_eq!(second.steps_done, 2);
    let send_id = UnitStore::new(&db)
        .get_step(&invite_id, "send-invite")
        .unwrap()
        .unwrap()
        .approval_id;
    assert!(!send_id.is_empty(), "send-invite 步骤应已记录审批 id");

    // The gated send step is editable; the old approval dies. An
    // executing plan refuses edits ("先取消"), so pause the plan
    // first — the pause is the product's own edit window for a
    // running plan; the plan drops back to pending_approval on edit.
    let plan = PlanStore::new(&db)
        .block(&plan_id, "drill", "drill pause plan", &now)
        .unwrap();
    assert_eq!(plan.status, PlanStatus::Blocked);
    let ok = edit_step(
        &db,
        &invite_id,
        "send-invite",
        1,
        &StepEdit { title: Some("发邀请（已修订）".into()), ..Default::default() },
        "user",
        &now,
    )
    .unwrap();
    assert!(ok.contains("v1 → v2"), "待审批步骤应可编辑，实际 {ok}");
    assert_eq!(
        ApprovalQueue::new(&db).get(&send_id).unwrap().status,
        ApprovalStatus::Invalidated,
        "旧审批应随版本失效"
    );
    assert!(
        UnitStore::new(&db)
            .get_step(&invite_id, "send-invite")
            .unwrap()
            .unwrap()
            .approval_id
            .is_empty(),
        "编辑应清空步骤的审批引用，下次续跑重新排队"
    );
}

/// The edit → resume flow, on the invite world (the brief world's
/// write no longer gates under ActNotify): editing the gated send
/// step invalidates its approval, and the resume then fails the
/// step visibly on the stale approval instead of re-dispatching —
/// an invalidated approval never triggers a new action (the same
/// rule the version-bump drill guards). No mail is sent.
#[test]
fn edit_gated_step_then_resume_fails_visibly_on_stale_approval() {
    let (db, dir, out, now, _) = setup();
    // Run 1 blocks on the plan approval, before any step runs.
    let first = run_worker(
        &db,
        &dir,
        out.path(),
        opts(None, Some("meeting-invite"), now, KillPoint::None),
    )
    .unwrap();
    assert!(first.blocked.is_some(), "第一轮应在计划审批上暂停");
    assert_eq!(first.steps_done, 0);
    assert_eq!(first.model_calls, 0, "计划审批前不得调模型");
    let task_id = first.task_id.clone();
    let plan_id = TaskStore::new(&db)
        .get(&task_id)
        .unwrap()
        .unwrap()
        .plan_id;
    approve_plan(&db, &plan_id, now);
    // Run 2 reads the mailbox/calendar, then blocks on the send
    // approval.
    let second = run_worker(
        &db,
        &dir,
        out.path(),
        opts(Some(task_id.clone()), None, now, KillPoint::None),
    )
    .unwrap();
    assert!(second.blocked.is_some(), "第二轮应在发送审批上暂停");
    assert_eq!(second.steps_done, 2);
    let old_id = UnitStore::new(&db)
        .get_step(&task_id, "send-invite")
        .unwrap()
        .unwrap()
        .approval_id;
    assert!(!old_id.is_empty(), "send-invite 步骤应已记录审批 id");

    // An executing plan refuses edits ("先取消"), so pause the plan
    // first — the pause is the product's own edit window for a
    // running plan; the edit drops it back to pending_approval.
    let plan = PlanStore::new(&db)
        .block(&plan_id, "drill", "drill pause plan", &now)
        .unwrap();
    assert_eq!(plan.status, PlanStatus::Blocked);

    let ok = edit_step(
        &db,
        &task_id,
        "send-invite",
        1,
        &StepEdit {
            title: Some("发邀请（已修订）".into()),
            expected: Some("邀请已发送（修订版）".into()),
            ..Default::default()
        },
        "user",
        &now,
    )
    .unwrap();
    assert!(ok.contains("v1 → v2"), "编辑应推进版本，实际 {ok}");
    assert_eq!(
        ApprovalQueue::new(&db).get(&old_id).unwrap().status,
        ApprovalStatus::Invalidated
    );

    // The edit dropped the plan back to pending_approval with a
    // fresh plan approval queued; approve it, then resume. The plan
    // step still carries the old (now invalidated) send approval,
    // so the resume fails the send step visibly instead of
    // re-dispatching — no fresh send approval, no mail, no silent
    // retry.
    approve_plan(&db, &plan_id, now);
    let third = run_worker(
        &db,
        &dir,
        out.path(),
        opts(Some(task_id.clone()), None, now, KillPoint::None),
    )
    .unwrap();
    assert_eq!(third.model_calls, 0, "续跑不得再调模型");
    assert_eq!(third.steps_done, 2);
    assert!(
        third.blocked.as_deref().is_some_and(|b| b.contains("已随计划版本失效")),
        "续跑应在失效审批上可见失败，实际 {:?}",
        third.blocked
    );
    let task = TaskStore::new(&db).get(&task_id).unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Blocked);
    assert_eq!(task.plan_version, 2);
    let send = UnitStore::new(&db)
        .get_step(&task_id, "send-invite")
        .unwrap()
        .unwrap();
    assert_eq!(send.status, hatch_tasks::ExecStatus::Failed);
    assert_eq!(send.failure_kind, "needs_human");
    assert!(send.output.contains("已随计划版本失效"), "失败原因须说明审批已失效，实际 {}", send.output);
    assert_eq!(send.title, "发邀请（已修订）", "编辑本身应已应用");
    assert!(send.approval_id.is_empty(), "失效步骤不得再挂审批引用");
    assert_eq!(
        ApprovalQueue::new(&db).get(&old_id).unwrap().status,
        ApprovalStatus::Invalidated,
        "旧发送审批应随版本失效"
    );
    assert!(
        ApprovalQueue::new(&db)
            .list(Some(ApprovalStatus::Pending))
            .unwrap()
            .is_empty(),
        "失效后不得再排新审批"
    );
    assert!(outbox_mails(&out).is_empty(), "失效审批不得发邮件");
}

