//! Owns the time and the cancellation that all startup admission steps share.

use crate::shutdown::startup_shutdown_signal;
use futures::future::BoxFuture;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use tokio_util::sync::CancellationToken;
use codex_app_server_transport::startup_cancelled;

const STARTUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) struct AdmissionWindow {
    pub(crate) deadline: tokio::time::Instant,
    /// Completes once when the caller or a shutdown signal cancels startup.
    pub(crate) signal: BoxFuture<'static, ()>,
}

impl AdmissionWindow {
    pub(crate) fn open(startup_cancellation: CancellationToken) -> Self {
        // Admission shares one budget, with signal supervision already active while
        // waiting. Native control-socket bind is retired under the startup locks
        // if admission is refused while Winsock is still completing it.
        let startup_deadline = tokio::time::Instant::now() + STARTUP_BUDGET;
        let startup_signal = async move {
            tokio::select! {
                _ = startup_cancellation.cancelled() => {}
                _ = startup_shutdown_signal() => {}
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

    /// Runs one step that goes on whether or not somebody waits for it, so giving up would only
    /// fail a start that is about to succeed. Its time does not count against the window.
    pub(crate) async fn finish<T>(
        &mut self,
        step: impl std::future::Future<Output = T>,
        running: &'static str,
    ) -> IoResult<T> {
        let started = tokio::time::Instant::now();
        tokio::pin!(step);
        let result = loop {
            tokio::select! {
                result = &mut step => break result,
                _ = &mut self.signal => return Err(startup_cancelled()),
                _ = tokio::time::sleep(STARTUP_BUDGET) => {
                    report_slow_startup(running, started.elapsed());
                }
            }
        };
        self.deadline += started.elapsed();
        Ok(result)
    }
}

/// Logging starts only once the database is open, so until then the line goes to stderr.
fn report_slow_startup(running: &str, elapsed: std::time::Duration) {
    let seconds = elapsed.as_secs();
    tracing::warn!(target: crate::APP_SERVER_LOG_TARGET, "startup is still {running} after {seconds} s");
    if !tracing::dispatcher::has_been_set() {
        #[allow(clippy::print_stderr)]
        {
            eprintln!("startup is still {running} after {seconds} s");
        }
    }
}
