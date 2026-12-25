//! Owns when a running command must be stopped.

use std::time::Duration;

use futures::future::select_all;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_EXEC_COMMAND_TIMEOUT_MS: u64 = 10_000;

/// Mechanism to terminate an exec invocation before it finishes naturally.
#[derive(Clone, Debug)]
pub enum ExecExpiration {
    Timeout(Duration),
    DefaultTimeout,
    Cancellation(CancellationToken),
    TimeoutOrCancellation {
        timeout: Duration,
        cancellation: CancellationToken,
    },
    CancellationSet(Vec<CancellationToken>),
    TimeoutOrCancellationSet {
        timeout: Duration,
        cancellations: Vec<CancellationToken>,
    },
}

/// Why an `ExecExpiration` completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecExpirationOutcome {
    /// The configured timeout elapsed.
    TimedOut,
    /// The cancellation token was cancelled.
    Cancelled,
}

impl From<Option<u64>> for ExecExpiration {
    fn from(timeout_ms: Option<u64>) -> Self {
        timeout_ms.map_or(ExecExpiration::DefaultTimeout, |timeout_ms| {
            ExecExpiration::Timeout(Duration::from_millis(timeout_ms))
        })
    }
}

impl From<u64> for ExecExpiration {
    fn from(timeout_ms: u64) -> Self {
        ExecExpiration::Timeout(Duration::from_millis(timeout_ms))
    }
}

impl ExecExpiration {
    /// Waits for this expiration and reports whether it timed out or was cancelled.
    pub async fn wait_with_outcome(self) -> ExecExpirationOutcome {
        match self {
            ExecExpiration::Timeout(duration) => {
                tokio::time::sleep(duration).await;
                ExecExpirationOutcome::TimedOut
            }
            ExecExpiration::DefaultTimeout => {
                tokio::time::sleep(Duration::from_millis(DEFAULT_EXEC_COMMAND_TIMEOUT_MS)).await;
                ExecExpirationOutcome::TimedOut
            }
            ExecExpiration::Cancellation(cancel) => {
                cancel.cancelled().await;
                ExecExpirationOutcome::Cancelled
            }
            ExecExpiration::CancellationSet(cancellations) => {
                wait_for_any_cancellation(cancellations).await;
                ExecExpirationOutcome::Cancelled
            }
            ExecExpiration::TimeoutOrCancellation {
                timeout,
                cancellation,
            } => {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => ExecExpirationOutcome::Cancelled,
                    _ = tokio::time::sleep(timeout) => ExecExpirationOutcome::TimedOut,
                }
            }
            ExecExpiration::TimeoutOrCancellationSet {
                timeout,
                cancellations,
            } => {
                tokio::select! {
                    biased;
                    _ = wait_for_any_cancellation(cancellations) => ExecExpirationOutcome::Cancelled,
                    _ = tokio::time::sleep(timeout) => ExecExpirationOutcome::TimedOut,
                }
            }
        }
    }

    pub(super) fn is_cancelled(&self) -> bool {
        match self {
            Self::Timeout(_) | Self::DefaultTimeout => false,
            Self::Cancellation(cancellation) | Self::TimeoutOrCancellation { cancellation, .. } => {
                cancellation.is_cancelled()
            }
            Self::CancellationSet(cancellations)
            | Self::TimeoutOrCancellationSet { cancellations, .. } => {
                cancellations.iter().any(CancellationToken::is_cancelled)
            }
        }
    }

    pub fn with_cancellation(self, cancellation: CancellationToken) -> Self {
        match self {
            ExecExpiration::Timeout(timeout) => ExecExpiration::TimeoutOrCancellation {
                timeout,
                cancellation,
            },
            ExecExpiration::DefaultTimeout => ExecExpiration::TimeoutOrCancellation {
                timeout: Duration::from_millis(DEFAULT_EXEC_COMMAND_TIMEOUT_MS),
                cancellation,
            },
            ExecExpiration::Cancellation(existing) => {
                ExecExpiration::CancellationSet(vec![existing, cancellation])
            }
            ExecExpiration::CancellationSet(mut cancellations) => {
                cancellations.push(cancellation);
                ExecExpiration::CancellationSet(cancellations)
            }
            ExecExpiration::TimeoutOrCancellation {
                timeout,
                cancellation: existing,
            } => ExecExpiration::TimeoutOrCancellationSet {
                timeout,
                cancellations: vec![existing, cancellation],
            },
            ExecExpiration::TimeoutOrCancellationSet {
                timeout,
                mut cancellations,
            } => {
                cancellations.push(cancellation);
                ExecExpiration::TimeoutOrCancellationSet {
                    timeout,
                    cancellations,
                }
            }
        }
    }
}

async fn wait_for_any_cancellation(cancellations: Vec<CancellationToken>) {
    if cancellations.is_empty() {
        std::future::pending::<()>().await;
        return;
    }
    let waits = cancellations
        .into_iter()
        .map(|cancellation| Box::pin(async move { cancellation.cancelled().await }))
        .collect::<Vec<_>>();
    let _ = select_all(waits).await;
}
