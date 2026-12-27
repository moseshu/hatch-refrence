use super::*;
use crate::clock::SystemClock;
use crate::engine::{FnHandler, JobContext, JobOutcome};
use crate::job::NewJob;
use std::sync::atomic::AtomicU32;

#[test]
fn stop_file_ends_the_loop_cleanly_and_releases_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    let tz = chrono_tz::Asia::Shanghai;
    let n = Arc::new(AtomicU32::new(0));
    let n2 = n.clone();
    let running = Arc::new(AtomicBool::new(false));
    let seen = running.clone();
    let engine = Engine::new(&db, tz).register(
        "k",
        Arc::new(FnHandler(move |_: &JobContext| {
            assert!(seen.load(Ordering::SeqCst), "running while a job runs");
            n2.fetch_add(1, Ordering::SeqCst);
            Ok(JobOutcome::Done { summary: "ok".into() })
        })),
    );
    let past = hatch_core::time::now() - chrono::Duration::minutes(31);
    JobStore::new(&db).add(&NewJob::new("j", "k", "every 30m"), &past, &tz).unwrap();
    let paths = DaemonPaths::in_dir(dir.path());
    let d = Daemon { engine: &engine, db: &db, paths: paths.clone(), config: DaemonConfig { tick: Duration::from_secs(30), running: running.clone(), ..Default::default() }, clock: &SystemClock };
    let stop = paths.stop.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        std::fs::write(stop, "stop").unwrap();
    });
    let started = std::time::Instant::now();
    let exit = d.run(&CancelToken::new()).unwrap();
    t.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "segmented sleep reacts quickly");
    assert_eq!((exit.ticks, exit.runs, exit.reason.as_str()), (1, 1, "stop file"));
    assert_eq!(n.load(Ordering::SeqCst), 1);
    assert!(!running.load(Ordering::SeqCst), "not running once it returned");
    assert!(!paths.lock.exists() && !paths.stop.exists());
    let st = status(&db, &paths).unwrap();
    assert_eq!((st.state.as_str(), st.alive), ("stopped", false));
}

#[test]
fn a_second_daemon_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_in_memory().unwrap();
    let engine = Engine::new(&db, chrono_tz::UTC);
    let paths = DaemonPaths::in_dir(dir.path());
    std::fs::write(&paths.lock, "1\n").unwrap(); // pid 1 is alive
    set(&db, "daemon_state", "running");
    let d = Daemon { engine: &engine, db: &db, paths, config: DaemonConfig { max_ticks: Some(1), ..Default::default() }, clock: &SystemClock };
    assert!(d.run(&CancelToken::new()).is_err());
    assert!(!d.config.running.load(Ordering::SeqCst));
}
