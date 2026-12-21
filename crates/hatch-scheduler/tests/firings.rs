//! A scheduled firing is one operation until a run of it completes
//! (fifteenth audit P0-2): its retries carry the operation of the run
//! that began it, read from the firing's own record, never from a
//! window of run history, and manual runs neither answer it nor decide
//! whether it is pending.

use chrono_tz::Tz;
use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_core::{CancelToken, Error, Result};
use hatch_scheduler::{
    Engine, FnHandler, JobContext, JobOutcome, JobStore, NewJob, RunStatus, Trigger,
};
use hatch_store::Db;
use std::sync::{Arc, Mutex};

const TZ: Tz = chrono_tz::UTC;

fn ts(s: &str) -> Timestamp {
    parse_rfc3339(s).unwrap()
}

/// What each run saw: its trigger, its run id and the operation it
/// carries out.
type Seen = Arc<Mutex<Vec<(Trigger, String, String)>>>;

/// An engine whose job fails, is cancelled or succeeds as `ending` says
/// for each run in turn (the last one repeats), recording what each run
/// saw.
fn engine<'a>(db: &'a Db, endings: Vec<&'static str>, stop: CancelToken) -> (Engine<'a>, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let endings = Arc::new(Mutex::new(endings));
    let handler = FnHandler(move |ctx: &JobContext| -> Result<JobOutcome> {
        record
            .lock()
            .unwrap()
            .push((ctx.trigger, ctx.run_id.clone(), ctx.operation()?));
        if ctx.trigger == Trigger::Manual {
            return Ok(JobOutcome::Done { summary: "manual".into() });
        }
        let mut left = endings.lock().unwrap();
        let ending = if left.len() > 1 { left.remove(0) } else { left[0] };
        match ending {
            "fail" => Err(Error::Connector("supplier timed out".into())),
            "cancel" => {
                stop.cancel("daemon stopping");
                Err(Error::Cancelled("daemon stopping".into()))
            }
            _ => Ok(JobOutcome::Done { summary: "done".into() }),
        }
    });
    let e = Engine::new(db, TZ)
        .with_heartbeat_secs(0)
        .register("k", Arc::new(handler));
    (e, seen)
}

fn add(db: &Db) -> String {
    let job = NewJob::new("daily", "k", "daily 09:00");
    JobStore::new(db)
        .add(&job, &ts("2027-03-01T08:00:00Z"), &TZ)
        .unwrap()
        .id
}

fn last(seen: &Seen) -> (Trigger, String, String) {
    seen.lock().unwrap().last().cloned().unwrap()
}

#[test]
fn a_retry_carries_the_operation_of_the_failed_run_however_many_runs_came_between() {
    let db = Db::open_in_memory().unwrap();
    let (e, seen) = engine(&db, vec!["fail", "ok"], CancelToken::new());
    let job = add(&db);
    let first = e.tick(&ts("2027-03-01T09:00:30Z"), &CancelToken::new()).unwrap();
    assert_eq!(first.runs[0].status, RunStatus::Failed);
    let began = first.runs[0].run_id.clone();
    assert_eq!(last(&seen).2, began, "a firing's first run begins its operation");
    let firing = JobStore::new(&db).open_firing(&job).unwrap().unwrap();
    assert_eq!((firing.operation.as_str(), firing.state.as_str()), (began.as_str(), "failed"));
    // More manual runs than any history window: each is its own operation.
    for i in 0..60 {
        let m = e
            .run_now("daily", &ts("2027-03-01T09:01:00Z"), &CancelToken::new())
            .unwrap();
        let (trigger, run, operation) = last(&seen);
        assert_eq!((trigger, operation.as_str()), (Trigger::Manual, run.as_str()), "manual run {i}");
        assert_eq!(m.status, RunStatus::Ok);
    }
    let retry = e.tick(&ts("2027-03-01T09:05:00Z"), &CancelToken::new()).unwrap();
    assert_eq!((retry.runs[0].trigger, retry.runs[0].status), (Trigger::Retry, RunStatus::Ok));
    assert_eq!(last(&seen).2, began, "the retry started a new operation");
    assert!(JobStore::new(&db).open_firing(&job).unwrap().is_none(), "a completed firing stays open");
    // The next firing is an operation of its own.
    let next = e.tick(&ts("2027-03-02T09:00:30Z"), &CancelToken::new()).unwrap();
    assert_eq!(next.runs[0].trigger, Trigger::Scheduled);
    assert_eq!(last(&seen).2, next.runs[0].run_id);
}

#[test]
fn a_manual_run_never_makes_a_cancelled_firing_look_answered() {
    let db = Db::open_in_memory().unwrap();
    let stop = CancelToken::new();
    let (e, seen) = engine(&db, vec!["cancel", "ok"], stop.clone());
    let job = add(&db);
    let first = e.tick(&ts("2027-03-01T09:00:30Z"), &stop).unwrap();
    assert_eq!(first.runs[0].status, RunStatus::Cancelled);
    let began = first.runs[0].run_id.clone();
    let m = e
        .run_now("daily", &ts("2027-03-01T09:10:00Z"), &CancelToken::new())
        .unwrap();
    assert_eq!(m.status, RunStatus::Ok);
    assert_eq!(JobStore::new(&db).get(&job).unwrap().last_status, "ok");
    let resumed = e.tick(&ts("2027-03-01T09:20:00Z"), &CancelToken::new()).unwrap();
    assert_eq!(resumed.runs[0].trigger, Trigger::Retry, "the manual run answered the firing");
    assert_eq!(last(&seen).2, began);
}

#[test]
fn a_run_whose_process_stopped_is_retried_as_the_same_operation() {
    let db = Db::open_in_memory().unwrap();
    let (e, seen) = engine(&db, vec!["ok"], CancelToken::new());
    let job = add(&db);
    let store = JobStore::new(&db);
    // A run began the firing and its process stopped before it ended.
    let run = store
        .start_run(&job, "scheduled", Some(ts("2027-03-01T09:00:00Z")), &ts("2027-03-01T09:00:10Z"))
        .unwrap();
    store
        .begin_firing(&job, &run, Some(ts("2027-03-01T09:00:00Z")), &ts("2027-03-01T09:00:10Z"))
        .unwrap();
    store.reap_interrupted(&ts("2027-03-01T09:05:00Z")).unwrap();
    let r = e.tick(&ts("2027-03-01T09:06:00Z"), &CancelToken::new()).unwrap();
    assert_eq!(r.runs[0].trigger, Trigger::Retry);
    assert_eq!(last(&seen).2, run);
    let f = store.open_firing(&job).unwrap();
    assert!(f.is_none(), "{f:?}");
}

#[test]
fn re_enabling_a_job_gives_up_its_pending_firing() {
    let db = Db::open_in_memory().unwrap();
    let (e, seen) = engine(&db, vec!["fail", "ok"], CancelToken::new());
    let job = add(&db);
    e.tick(&ts("2027-03-01T09:00:30Z"), &CancelToken::new()).unwrap();
    let store = JobStore::new(&db);
    assert!(store.open_firing(&job).unwrap().is_some());
    store
        .set_enabled(&job, false, "paused", &ts("2027-03-01T10:00:00Z"), &TZ)
        .unwrap();
    store
        .set_enabled(&job, true, "", &ts("2027-03-01T10:00:00Z"), &TZ)
        .unwrap();
    assert!(store.open_firing(&job).unwrap().is_none());
    let r = e.tick(&ts("2027-03-02T09:00:30Z"), &CancelToken::new()).unwrap();
    assert_eq!(r.runs[0].trigger, Trigger::Scheduled);
    assert_eq!(last(&seen).2, r.runs[0].run_id);
}

/// One run of `job`, recorded the way the version before recorded it.
fn past_run(db: &Db, job: &str, trigger: &str, status: RunStatus, at: &str) -> String {
    let store = JobStore::new(db);
    let run = store.start_run(job, trigger, Some(ts(at)), &ts(at)).unwrap();
    if status != RunStatus::Running {
        store.finish_run(&run, status, "", "", &ts(at)).unwrap();
    }
    run
}

fn job_named(db: &Db, name: &str) -> String {
    let job = NewJob::new(name, "k", "daily 09:00");
    JobStore::new(db)
        .add(&job, &ts("2027-03-01T08:00:00Z"), &TZ)
        .unwrap()
        .id
}

/// Sixteenth audit P0-3: a database from before firings were recorded
/// gets each unfinished firing's operation from the job's whole run
/// history, the way the versions before computed it; a firing whose
/// operation cannot be found pauses its job instead of being guessed; a
/// job with nothing unfinished is left alone.
#[test]
fn an_upgraded_database_recovers_each_unfinished_firing_or_pauses_its_job() {
    let db = Db::open_in_memory().unwrap();
    let store = JobStore::new(&db);
    // Failed, then more manual runs than any history window, then a
    // failed retry: the firing's operation is its first failed run.
    let failed = job_named(&db, "failed");
    past_run(&db, &failed, "scheduled", RunStatus::Ok, "2027-02-28T09:00:00Z");
    let head = past_run(&db, &failed, "scheduled", RunStatus::Failed, "2027-03-01T09:00:00Z");
    for i in 0..60 {
        past_run(&db, &failed, "manual", RunStatus::Ok, &format!("2027-03-01T09:01:{:02}Z", i % 60));
    }
    past_run(&db, &failed, "retry", RunStatus::Failed, "2027-03-01T09:05:00Z");
    store.set_state(&failed, Some(ts("2027-03-01T09:00:00Z")), None, 2, None, "failed").unwrap();
    // Cancelled, then a manual run that overwrote the job's last status.
    let cancelled = job_named(&db, "cancelled");
    let stopped = past_run(&db, &cancelled, "scheduled", RunStatus::Cancelled, "2027-03-01T09:00:00Z");
    past_run(&db, &cancelled, "manual", RunStatus::Ok, "2027-03-01T09:02:00Z");
    store.set_state(&cancelled, Some(ts("2027-03-01T09:00:00Z")), None, 0, None, "ok").unwrap();
    // A run whose process stopped before it ended.
    let crashed = job_named(&db, "crashed");
    let running = past_run(&db, &crashed, "scheduled", RunStatus::Running, "2027-03-01T09:00:00Z");
    // Waiting for a retry with no run on record.
    let orphan = job_named(&db, "orphan");
    store.set_state(&orphan, Some(ts("2027-03-01T09:00:00Z")), None, 1, None, "failed").unwrap();
    // Completed.
    let done = job_named(&db, "done");
    past_run(&db, &done, "scheduled", RunStatus::Ok, "2027-03-01T09:00:00Z");
    // A failure since given up by re-enabling (failures cleared).
    let given_up = job_named(&db, "given-up");
    past_run(&db, &given_up, "scheduled", RunStatus::Failed, "2027-03-01T09:00:00Z");

    db.conn()
        .execute_batch("DROP TABLE job_firings; DROP TABLE job_conversations;")
        .unwrap();
    db.migrate().unwrap();

    let firing = store.open_firing(&failed).unwrap().expect("the failed firing");
    assert_eq!((firing.operation.as_str(), firing.attempts), (head.as_str(), 2));
    assert_eq!(store.open_firing(&cancelled).unwrap().unwrap().operation, stopped);
    assert_eq!(store.open_firing(&crashed).unwrap().unwrap().operation, running);
    let paused = store.get(&orphan).unwrap();
    assert!(!paused.enabled && paused.disabled_reason.contains("核对"), "{paused:?}");
    assert!(store.open_firing(&orphan).unwrap().is_none());
    for job in [&done, &given_up] {
        assert!(store.open_firing(job).unwrap().is_none());
        assert!(store.get(job).unwrap().enabled);
    }
    // Recovered once: opening the database again changes nothing.
    db.migrate().unwrap();
    assert_eq!(store.open_firing(&failed).unwrap().unwrap().attempts, 2);

    // The retry carries the recovered operation.
    let (e, seen) = engine(&db, vec!["ok"], CancelToken::new());
    let r = e.tick(&ts("2027-03-01T09:30:00Z"), &CancelToken::new()).unwrap();
    let retried: Vec<_> = r.runs.iter().filter(|r| r.job_name == "failed").collect();
    assert_eq!(retried[0].trigger, Trigger::Retry);
    assert!(
        seen.lock().unwrap().iter().any(|(t, run, op)| *t == Trigger::Retry
            && *run == retried[0].run_id
            && *op == head),
        "{:?}",
        seen.lock().unwrap()
    );
}

#[test]
fn manual_completion_preserves_schedule_changes_made_during_the_run() {
    for ending in ["ok", "fail", "cancel"] {
        let db = Db::open_in_memory().unwrap();
        let job = add(&db);
        // Finish a scheduled run between reading the job for run_now and
        // saving the manual outcome. No wall-clock sleeps or races.
        let manual = FnHandler(move |ctx: &JobContext| -> Result<JobOutcome> {
            let stop = CancelToken::new();
            let (scheduled, _) = engine(ctx.db, vec![ending], stop.clone());
            let report = scheduled.tick(&ts("2027-03-01T09:00:01Z"), &stop)?;
            assert_eq!(report.runs.len(), 1);
            Ok(JobOutcome::Done { summary: "read only".into() })
        });
        let e = Engine::new(&db, TZ).register("k", Arc::new(manual));
        let r = e.run_now(&job, &ts("2027-03-01T08:59:59Z"), &CancelToken::new()).unwrap();
        assert_eq!(r.status, RunStatus::Ok);
        let store = JobStore::new(&db);
        let current = store.get(&job).unwrap();
        assert_eq!(current.last_run_at, Some(ts("2027-03-01T09:00:01Z")));
        match ending {
            "ok" => {
                assert_eq!(current.next_run_at, Some(ts("2027-03-02T09:00:00Z")));
                assert!(store.due(&ts("2027-03-01T09:00:05Z")).unwrap().is_empty());
            }
            "fail" => {
                assert_eq!(current.consecutive_failures, 1);
                assert!(current.retry_at.is_some());
                assert!(store.due(&ts("2027-03-01T09:00:05Z")).unwrap().is_empty());
            }
            _ => {
                assert_eq!(current.last_status, "cancelled");
                assert!(store.open_firing(&job).unwrap().is_some());
            }
        }
    }
}

#[test]
fn interrupted_firing_migration_retries_even_if_the_table_already_exists() {
    for partial in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.db");
        let db = Db::open(&path).unwrap();
        let job = job_named(&db, "pending");
        let head = past_run(&db, &job, "scheduled", RunStatus::Failed, "2027-03-01T09:00:00Z");
        JobStore::new(&db).set_state(&job, Some(ts("2027-03-01T09:00:00Z")), None, 1, None, "failed").unwrap();
        db.delete_meta("job_firings_recovered_v1").unwrap();
        if !partial {
            db.conn().execute_batch("DROP TABLE job_firings").unwrap();
        }
        db.conn().execute_batch(
            "CREATE TRIGGER fault BEFORE INSERT ON audit WHEN NEW.event='job_firing_recovered'
             BEGIN SELECT RAISE(ABORT,'recovery interrupted'); END;"
        ).unwrap();
        drop(db);
        assert!(Db::open(&path).is_err());
        let c = hatch_store::Connection::open(&path).unwrap();
        let created: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='job_firings')",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(created, partial);
        c.execute_batch("DROP TRIGGER fault").unwrap();
        drop(c);
        let db = Db::open(&path).unwrap();
        db.migrate().unwrap();
        assert_eq!(JobStore::new(&db).open_firing(&job).unwrap().unwrap().operation, head);
        let events = db.audit_tail(20).unwrap();
        assert_eq!(events.iter().filter(|e| e.event == "job_firing_recovered").count(), 1);
    }
}

/// Each run keeps the operation it carried out after its firing completes
/// and the firing record is gone, so later readers (a rerun's facts) find
/// it by identity instead of by due time. Manual runs record none and are
/// their own operation.
#[test]
fn each_run_keeps_its_operation_after_the_firing_completes() {
    let db = Db::open_in_memory().unwrap();
    let (e, _seen) = engine(&db, vec!["fail", "ok"], CancelToken::new());
    let job = add(&db);
    let first = e.tick(&ts("2027-03-01T09:00:30Z"), &CancelToken::new()).unwrap();
    let began = first.runs[0].run_id.clone();
    let manual = e.run_now("daily", &ts("2027-03-01T09:01:00Z"), &CancelToken::new()).unwrap();
    let retry = e.tick(&ts("2027-03-01T09:05:00Z"), &CancelToken::new()).unwrap();
    assert_eq!(retry.runs[0].trigger, Trigger::Retry);
    let store = JobStore::new(&db);
    assert!(store.open_firing(&job).unwrap().is_none());
    let runs = store.history(Some(&job), 10).unwrap();
    let find = |id: &str| runs.iter().find(|r| r.id == id).unwrap().clone();
    assert_eq!(find(&began).operation(), Some(began.as_str()));
    assert_eq!(find(&retry.runs[0].run_id).operation(), Some(began.as_str()));
    let manual = find(&manual.run_id);
    assert_eq!((manual.operation.as_str(), manual.operation()), ("", Some(manual.id.as_str())));
}
