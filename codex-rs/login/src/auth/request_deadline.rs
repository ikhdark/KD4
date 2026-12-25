//! Owns the single time budget of one auth endpoint call.

use std::future::Future;
use std::future::poll_fn;
use std::task::Poll;
use std::time::Duration;

use tokio::time::Instant;

/// One budget for a fixed auth call, including client preparation and response body I/O.
pub(crate) struct AuthRequestDeadline(Instant);

impl AuthRequestDeadline {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self(Instant::now() + timeout)
    }

    pub(crate) fn remaining(&self) -> std::io::Result<Duration> {
        self.0
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(Self::timed_out)
    }

    pub(crate) async fn run<T>(&self, operation: impl Future<Output = T>) -> std::io::Result<T> {
        let mut operation = std::pin::pin!(operation);
        let enforce_deadline = poll_fn(|cx| {
            // The timer can poll a ready inner future first. Do not start or resume I/O
            // once the budget is spent.
            if Instant::now() >= self.0 {
                return Poll::Ready(Err(Self::timed_out()));
            }
            operation.as_mut().poll(cx).map(Ok)
        });
        tokio::time::timeout_at(self.0, enforce_deadline)
            .await
            .map_err(|_| Self::timed_out())?
    }

    fn timed_out() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "auth HTTP request timed out")
    }
}
