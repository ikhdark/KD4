//! Owns the time and the cancellation that all startup admission steps share.

use crate::shutdown::startup_shutdown_signal;
use futures::future::BoxFuture;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use tokio_util::sync::CancellationToken;

pub(crate) struct AdmissionWindow {
    pub(crate) deadline: tokio::time::Instant,
    /// Completes once when the caller or a shutdown signal cancels startup.
    pub(crate) signal: BoxFuture<'static, ()>,
}

impl AdmissionWindow {
    pub(crate) fn open(
        startup_cancellation: CancellationToken,
        install_shutdown_signal_handler: bool,
    ) -> Self {
        // Admission shares one budget, with signal supervision already active while
        // waiting. Native control-socket bind is retired under the startup locks
        // if admission is refused while Winsock is still completing it.
        let startup_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let startup_signal = async move {
            tokio::select! {
                _ = startup_cancellation.cancelled() => {}
                _ = startup_shutdown_signal(tokio::signal::ctrl_c()),
                    if install_shutdown_signal_handler => {}
            }
        };
        Self {
            deadline: startup_deadline,
            signal: Box::pin(startup_signal),
        }
    }

    /// Runs one step inside the window. `timed_out` is the error when the deadline wins.
    pub(crate) async fn admit<T>(
        &mut self,
        step: impl std::future::Future<Output = T>,
        timed_out: &'static str,
    ) -> IoResult<T> {
        tokio::select! {
            result = tokio::time::timeout_at(self.deadline, step) =>
                result.map_err(|_| std::io::Error::new(ErrorKind::TimedOut, timed_out)),
            _ = &mut self.signal => Err(startup_cancelled()),
        }
    }
}

pub(crate) fn startup_cancelled() -> std::io::Error {
    std::io::Error::new(ErrorKind::Interrupted, "app-server startup cancelled")
}
