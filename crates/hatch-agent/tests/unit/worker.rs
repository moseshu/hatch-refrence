use super::*;
use hatch_core::time::now;
use hatch_core::{CancelToken, Trust};
use hatch_llm::scripted::ScriptedModel;
use hatch_llm::{ChatMessage, ChatResponse};
use hatch_scheduler::Trigger;
use hatch_store::params;
use tempfile::TempDir;

fn test_db() -> (TempDir, Db) {
    let dir = TempDir::new().unwrap();
    let db = Db::open(&dir.path().join("hatch.db")).unwrap();
    (dir, db)
}

fn fill_session(db: &Db, n_user_turns: usize) -> (String, Vec<i64>) {
    let sessions = SessionStore::new(db);
    let now = now();
    let id = sessions.create("test", &now).unwrap();
    let mut seqs = Vec::new();
    for i in 0..n_user_turns {
        seqs.push(
            sessions
                .append(
                    &id,
                    &ChatMessage::user(format!("用户消息 {i} ")),
                    Trust::User,
                    &now,
                )
                .unwrap(),
        );
        sessions
            .append(
                &id,
                &ChatMessage::assistant(format!("助手回复 {i}")),
                Trust::System,
                &now,
            )
            .unwrap();
    }
    (id, seqs)
}

/// Run the handler the way the engine would: a run row is opened
/// first and closed with the outcome, so `job_runs` history is real.
fn run_worker(db: &Db, job_name: &str, router: Option<RouterFactory>) -> JobOutcome {
    let store = JobStore::new(db);
    let job = store.get(job_name).unwrap();
    let run_id = store.start_run(&job.id, "manual", None, &now()).unwrap();
    let ctx = JobContext {
        job: &job,
        db,
        now: now(),
        tz: chrono_tz::Asia::Shanghai,
        cancel: CancelToken::new(),
        trigger: Trigger::Manual,
        run_id: run_id.clone(),
    };
    let outcome = CompactionWorker { router }.run(&ctx);
    let (status, summary) = match &outcome {
        Ok(JobOutcome::Done { summary }) => (RunStatus::Ok, summary.clone()),
        Ok(JobOutcome::Skipped { reason }) => (RunStatus::Skipped, reason.clone()),
        Err(e) => (RunStatus::Failed, e.to_string()),
    };
    store
        .finish_run(&run_id, status, &summary, "", &now())
        .unwrap();
    outcome.unwrap()
}

#[test]
fn request_dedupes_per_session() {
    let (_dir, db) = test_db();
    let (id, _) = fill_session(&db, 3);
    let now = now();
    let tz = chrono_tz::Asia::Shanghai;
    assert!(request_compaction(&db, &id, 4, &now, &tz).unwrap());
    assert!(!request_compaction(&db, &id, 4, &now, &tz).unwrap());
    assert!(!request_compaction(&db, &id, 5, &now, &tz).unwrap());
    assert_eq!(JobStore::new(&db).list().unwrap().len(), 1);
}

#[test]
fn request_rearms_after_completion_and_keeps_history() {
    let (_dir, db) = test_db();
    let (id, seqs) = fill_session(&db, 3);
    let now = now();
    let tz = chrono_tz::Asia::Shanghai;
    assert!(request_compaction(&db, &id, seqs[1], &now, &tz).unwrap());
    let name = job_name(&id);
    assert!(matches!(
        run_worker(&db, &name, None),
        JobOutcome::Done { .. }
    ));
    // Simulate what the engine does after a run: a once-job has no
    // next firing, so it is dormant. A new request then replaces it,
    // and the old run stays in history under the old job id.
    let old_id = JobStore::new(&db).get(&name).unwrap().id;
    JobStore::new(&db)
        .set_state(&old_id, None, None, 0, Some(now), "ok")
        .unwrap();
    assert!(request_compaction(&db, &id, seqs[2], &now, &tz).unwrap());
    assert_eq!(JobStore::new(&db).list().unwrap().len(), 1);
    assert_eq!(
        JobStore::new(&db).history(Some(&old_id), 10).unwrap().len(),
        1
    );
}

#[test]
fn worker_writes_summary_and_keeps_later_messages_live() {
    let (_dir, db) = test_db();
    let (id, seqs) = fill_session(&db, 4);
    let now = now();
    let tz = chrono_tz::Asia::Shanghai;
    // Compact up to the 2nd user turn; its assistant reply and the
    // 3rd/4th turns were appended after the boundary and must stay live.
    assert!(request_compaction(&db, &id, seqs[1], &now, &tz).unwrap());
    let name = job_name(&id);
    assert!(matches!(
        run_worker(&db, &name, None),
        JobOutcome::Done { .. }
    ));
    let (summary, live) = SessionStore::new(&db).active(&id).unwrap();
    assert!(summary.is_some(), "next turn must see the summary");
    assert_eq!(
        live.len(),
        5,
        "reply to the compacted turn + two later turns stay live"
    );
    assert!(live.iter().all(|m| m.seq > seqs[1]));
}

#[test]
fn worker_is_idempotent() {
    let (_dir, db) = test_db();
    let (id, seqs) = fill_session(&db, 3);
    let now = now();
    let tz = chrono_tz::Asia::Shanghai;
    assert!(request_compaction(&db, &id, seqs[1], &now, &tz).unwrap());
    let name = job_name(&id);
    assert!(matches!(
        run_worker(&db, &name, None),
        JobOutcome::Done { .. }
    ));
    assert!(matches!(
        run_worker(&db, &name, None),
        JobOutcome::Skipped { .. }
    ));
    // Still exactly one summary row: the second run wrote nothing.
    let (summary, _) = SessionStore::new(&db).active(&id).unwrap();
    assert!(summary.is_some());
}

#[test]
fn worker_uses_model_when_configured() {
    let (_dir, db) = test_db();
    let (id, seqs) = fill_session(&db, 2);
    let now = now();
    let tz = chrono_tz::Asia::Shanghai;
    assert!(request_compaction(&db, &id, seqs[0], &now, &tz).unwrap());
    let model = Arc::new(ScriptedModel::ok(
        "c",
        vec![ChatResponse::text("模型写的摘要：用户问了两件事")],
    ));
    let factory: RouterFactory = Arc::new(move || Ok(Router::single(model.clone())));
    let name = job_name(&id);
    let outcome = run_worker(&db, &name, Some(factory));
    assert!(matches!(outcome, JobOutcome::Done { summary } if summary.contains("模型摘要")));
    let (summary, _) = SessionStore::new(&db).active(&id).unwrap();
    assert!(summary.unwrap().contains("模型写的摘要"));
}

#[test]
fn compaction_due_decisions() {
    let (_dir, db) = test_db();
    let (id, _) = fill_session(&db, 2);
    let now = now();
    let tz = chrono_tz::Asia::Shanghai;
    assert_eq!(compaction_due(&db, &id, &now).unwrap(), None);
    assert!(request_compaction(&db, &id, 2, &now, &tz).unwrap());
    // Fires 1s in the future: not due yet.
    assert_eq!(compaction_due(&db, &id, &now).unwrap(), None);
    // Move the firing into the past: due.
    let name = job_name(&id);
    let past = to_rfc3339(&(now - chrono::Duration::seconds(10)));
    db.conn()
        .execute(
            "UPDATE jobs SET next_run_at = ?1 WHERE name = ?2",
            params![past, name],
        )
        .unwrap();
    assert_eq!(compaction_due(&db, &id, &now).unwrap(), Some(name.clone()));
    // A run currently in flight: not due (the daemon already has it).
    let job = JobStore::new(&db).get(&name).unwrap();
    JobStore::new(&db)
        .start_run(&job.id, "manual", None, &now)
        .unwrap();
    assert_eq!(compaction_due(&db, &id, &now).unwrap(), None);
}
