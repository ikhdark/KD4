//! Owns the time budget of a finite command.

use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;

pub(super) const FINITE_CLEANUP_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub(super) struct FiniteCommand {
    pub(crate) deadline: Instant,
    pub(crate) confirmed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl FiniteCommand {
    pub(super) fn cleanup_limit(&self) -> Instant {
        self.deadline.checked_add(FINITE_CLEANUP_TIMEOUT).unwrap_or(self.deadline)
    }

    pub(super) fn confirm(&self) {
        self.confirmed.store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn is_confirmed(&self) -> bool {
        self.confirmed.load(std::sync::atomic::Ordering::Acquire)
    }
}

pub(super) fn command_deadline(timeout: Duration) -> Result<Instant> {
    Instant::now().checked_add(timeout)
        .context("--command-timeout-seconds exceeds the representable deadline")
}

pub(super) async fn until<T>(
    deadline: Option<Instant>,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline.into(), operation)
            .await
            .context("operation deadline expired")?,
        None => operation.await,
    }
}
