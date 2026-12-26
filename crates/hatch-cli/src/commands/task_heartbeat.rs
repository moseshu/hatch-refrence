//! Proof of life for a running task.
//!
//! The runners heartbeat only between steps, and with the clock they
//! were claimed at. A step on the real model takes minutes, so a live
//! task would look dead to the watchdog and be handed back mid-run.
//! [`Heartbeat`] beats on its own thread, in real time, for as long as
//! the run holds it; dropping it (return, error or panic) stops the
//! beats, so a dead run is still found.

use hatch_core::time::now;
use hatch_store::Db;
use hatch_tasks::{Lease, TaskStore};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// The longest gap between two beats.
const MAX_INTERVAL_SECS: u64 = 30;

pub(crate) struct Heartbeat {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Heartbeat {
    /// Beat every `every` until dropped. A refused beat (the task was
    /// paused, cancelled or taken over) changes nothing: the lease
    /// guard in the store already protects the new owner.
    pub(crate) fn start(db: &Arc<Db>, task_id: &str, lease: &Lease, every: Duration) -> Self {
        let (stop, stopped) = channel::<()>();
        let (db, task_id, lease) = (Arc::clone(db), task_id.to_string(), lease.clone());
        let thread = std::thread::spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                let _ = TaskStore::new(&db).heartbeat(&task_id, &lease, &now());
            }
        });
        Heartbeat {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// How often to beat: several beats must fit into both the lease and
/// the watchdog's patience.
pub(crate) fn interval(lease_ttl_secs: u64, stale_after_secs: u64) -> Duration {
    let secs = lease_ttl_secs.min(stale_after_secs) / 4;
    Duration::from_secs(secs.clamp(1, MAX_INTERVAL_SECS))
}
