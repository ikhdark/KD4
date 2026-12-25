//! Reports a call as abandoned when its future is dropped.

use std::time::Duration;
use std::time::Instant;

pub(super) const ABANDONED_OUTCOME: &str = "abandoned";

pub(super) const ABANDONED_TAGS: [(&str, &str); 2] = [
    ("outcome", ABANDONED_OUTCOME),
    ("success", "unknown"),
];

pub(super) struct PendingObservation<F: FnOnce(Duration)> {
    started: Instant,
    abandoned: Option<F>,
}

impl<F: FnOnce(Duration)> PendingObservation<F> {
    pub(super) fn new(abandoned: F) -> Self {
        Self {
            started: Instant::now(),
            abandoned: Some(abandoned),
        }
    }
    pub(super) fn finish(mut self) -> Duration {
        self.abandoned = None;
        self.started.elapsed()
    }
}

impl<F: FnOnce(Duration)> Drop for PendingObservation<F> {
    fn drop(&mut self) {
        if let Some(abandoned) = self.abandoned.take() {
            abandoned(self.started.elapsed());
        }
    }
}
