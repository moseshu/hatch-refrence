//! Cooperative cancellation.
//!
//! A [`CancelToken`] is cheap to clone (shared state behind an `Arc`). Tokens
//! form a tree: [`CancelToken::child`] creates a token that is cancelled when
//! its parent is, while cancelling the child leaves the parent and siblings
//! untouched. Long-running work (the turn loop, model calls, sandboxed
//! commands, web fetches, sub-agents) polls [`CancelToken::is_cancelled`] at
//! safe points and stops with the third terminal state — *cancelled* — which
//! is neither success nor failure. Effects that already happened are not
//! rolled back.

use crate::{Error, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Default)]
struct Inner {
    flag: AtomicBool,
    reason: Mutex<Option<String>>,
    parent: Option<CancelToken>,
}

#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    inner: Arc<Inner>,
}

impl CancelToken {
    /// A fresh root token.
    pub fn new() -> Self {
        Self::default()
    }

    /// A token cancelled together with `self`, but cancellable on its own.
    pub fn child(&self) -> Self {
        CancelToken { inner: Arc::new(Inner { parent: Some(self.clone()), ..Default::default() }) }
    }

    /// Request cancellation. The first reason wins.
    pub fn cancel(&self, reason: impl Into<String>) {
        let mut r = self.inner.reason.lock().unwrap_or_else(|p| p.into_inner());
        if r.is_none() {
            *r = Some(reason.into());
        }
        self.inner.flag.store(true, Ordering::SeqCst);
    }

    /// Cancelled directly or through any ancestor.
    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::SeqCst) || self.inner.parent.as_ref().is_some_and(|p| p.is_cancelled())
    }

    /// The reason given by whichever token in the chain was cancelled first
    /// (own reason preferred).
    pub fn reason(&self) -> Option<String> {
        if self.inner.flag.load(Ordering::SeqCst) {
            if let Some(r) = self.inner.reason.lock().unwrap_or_else(|p| p.into_inner()).clone() {
                return Some(r);
            }
        }
        self.inner.parent.as_ref().and_then(|p| p.reason())
    }

    /// `Err(Error::Cancelled)` once cancelled.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled(self.reason().unwrap_or_else(|| "cancelled".into())))
        } else {
            Ok(())
        }
    }

    /// Sleep up to `d`, waking early (and returning `true`) on cancellation.
    pub fn sleep(&self, d: Duration) -> bool {
        let step = Duration::from_millis(20);
        let mut left = d;
        while !left.is_zero() {
            if self.is_cancelled() {
                return true;
            }
            let s = left.min(step);
            std::thread::sleep(s);
            left -= s;
        }
        self.is_cancelled()
    }
}

#[cfg(test)]
#[path = "../tests/unit/cancel.rs"]
mod tests;
