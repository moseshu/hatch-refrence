//! Cancellable model calls.
//!
//! Blocking HTTP calls cannot be interrupted from outside, so a cancellable
//! call runs on a worker thread while the caller waits on a channel and polls
//! the [`CancelToken`]. On cancellation the caller returns immediately with a
//! `Cancelled` error; the worker is told to abort (the SSE reader checks the
//! flag between chunks and drops the connection) and finishes on its own.
//! A buffered request that is already in flight completes server-side — its
//! usage is not recorded, because the answer is discarded.
//!
//! Each worker holds a [`Workers`] lease until its model call returns, so an
//! owner can tell when no abandoned call is still running (see
//! `Router::begin_independent_run`) without slowing the caller's return.

use crate::stream::{StreamEvent, StreamSink};
use crate::types::{ChatModel, ChatRequest, ChatResponse};
use crate::LlmError;
use hatch_core::CancelToken;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Model worker threads still running, including calls whose caller was
/// cancelled and has already returned.
#[derive(Clone, Default)]
pub(crate) struct Workers(Arc<(Mutex<usize>, Condvar)>);

impl Workers {
    fn lease(&self) -> WorkerLease {
        *self.0 .0.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        WorkerLease(self.clone())
    }

    pub(crate) fn running(&self) -> usize {
        *self.0 .0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Wait up to `max` for every worker to end; whether they all did.
    pub(crate) fn wait_idle(&self, max: Duration) -> bool {
        let (count, ended) = &*self.0;
        let guard = count.lock().unwrap_or_else(|p| p.into_inner());
        let (guard, _) = ended
            .wait_timeout_while(guard, max, |n| *n > 0)
            .unwrap_or_else(|p| p.into_inner());
        *guard == 0
    }
}

/// Held by one worker thread from before it starts until its model call
/// returns; released even if the thread never starts or unwinds.
struct WorkerLease(Workers);

impl Drop for WorkerLease {
    fn drop(&mut self) {
        let (count, ended) = &*self.0 .0;
        *count.lock().unwrap_or_else(|p| p.into_inner()) -= 1;
        ended.notify_all();
    }
}

thread_local! {
    static ABORT: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// True when the current (worker) thread's call was abandoned.
pub(crate) fn aborted() -> bool {
    ABORT.with(|a| a.borrow().as_ref().is_some_and(|f| f.load(Ordering::SeqCst)))
}

enum Msg {
    Event(StreamEvent),
    Done(Result<ChatResponse, LlmError>),
}

fn cancelled(token: &CancelToken) -> LlmError {
    LlmError::cancelled(token.reason().unwrap_or_else(|| "cancelled".into()))
}

/// Run one model attempt (buffered when `sink` is `None`, streaming otherwise)
/// so that `token` can stop it at any time.
pub(crate) fn call(
    model: &Arc<dyn ChatModel>,
    req: &ChatRequest,
    token: &CancelToken,
    mut sink: Option<&mut StreamSink<'_>>,
    workers: &Workers,
) -> Result<ChatResponse, LlmError> {
    if token.is_cancelled() {
        return Err(cancelled(token));
    }
    let (tx, rx) = mpsc::channel::<Msg>();
    let abort = Arc::new(AtomicBool::new(false));
    let (m, r, flag, streaming) = (model.clone(), req.clone(), abort.clone(), sink.is_some());
    let lease = workers.lease();
    std::thread::Builder::new()
        .name("hatch-model-call".into())
        .spawn(move || {
            ABORT.with(|a| *a.borrow_mut() = Some(flag));
            let res = if streaming {
                let events = tx.clone();
                m.chat_stream(&r, &mut |e| {
                    let _ = events.send(Msg::Event(e));
                })
            } else {
                m.chat(&r)
            };
            // Released before the result is sent: once the caller has it,
            // this worker no longer counts as running.
            drop(lease);
            let _ = tx.send(Msg::Done(res));
        })
        .map_err(|e| LlmError::transient(format!("cannot start model call thread: {e}")))?;
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Msg::Event(e)) => {
                if let Some(s) = sink.as_mut() {
                    s(e);
                }
            }
            Ok(Msg::Done(res)) => return res,
            Err(RecvTimeoutError::Timeout) => {
                if token.is_cancelled() {
                    abort.store(true, Ordering::SeqCst);
                    return Err(cancelled(token));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(LlmError::permanent("model call ended without a result"));
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/cancel.rs"]
mod tests;
