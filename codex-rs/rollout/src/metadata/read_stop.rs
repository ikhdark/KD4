//! Owns cooperative cancellation of a blocking rollout scan.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// A running blocking scan cannot be cancelled by dropping its join handle.
#[derive(Clone)]
pub(crate) struct BackfillReadStop {
    pub(super) runtime: Option<codex_state::StateRuntime>,
    pub(super) abandoned: Arc<AtomicBool>,
    pub(super) speculative_cancel: Option<Arc<AtomicBool>>,
}

impl BackfillReadStop {
    pub(crate) fn for_request() -> (Self, BackfillReadScope) {
        let stop = Self {
            runtime: None,
            abandoned: Arc::new(AtomicBool::new(false)),
            speculative_cancel: None,
        };
        (stop.clone(), BackfillReadScope(stop))
    }

    pub(super) fn requested(&self) -> bool {
        self.abandoned.load(Ordering::Relaxed)
            || self.speculative_cancel.as_ref().is_some_and(|cancel| cancel.load(Ordering::Relaxed))
            || self
                .runtime
                .as_ref()
                .is_some_and(codex_state::StateRuntime::backfill_stop_requested)
    }

    pub(super) fn abandon(&self) {
        self.abandoned.store(true, Ordering::Relaxed);
    }

    pub(crate) fn check(&self) -> std::io::Result<()> {
        if self.requested() {
            // A buffered read retries Interrupted, so return a terminal error.
            return Err(std::io::Error::other("rollout projection cancelled"));
        }
        Ok(())
    }
}

pub(crate) struct BackfillReadScope(pub(super) BackfillReadStop);

impl Drop for BackfillReadScope {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

pub(crate) struct BackfillReader<'a, R>(pub R, pub Option<&'a BackfillReadStop>);

impl<R: std::io::Read> std::io::Read for BackfillReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(stop) = self.1 {
            stop.check()?;
        }
        self.0.read(buf)
    }
}
