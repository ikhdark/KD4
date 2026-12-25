//! Owns running a blocking Windows process call under a deadline.

use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time::Instant;

/// Upper bound for synchronous Windows process operations moved off Tokio's
/// async worker threads.
#[cfg(windows)]
pub const WINDOWS_PROCESS_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// A blocking native operation checks this immediately before each commit point.
/// Once a native call has started, its worker still owns the result and cleanup.
#[cfg(windows)]
pub(crate) struct WindowsOperation {
    deadline: Instant,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(windows)]
impl WindowsOperation {
    pub(crate) fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Windows process operation cancelled",
            ));
        }
        if Instant::now() >= self.deadline {
            return Err(windows_operation_timeout());
        }
        Ok(())
    }
}

#[cfg(windows)]
fn windows_operation_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Windows process operation deadline expired",
    )
}

/// Run a synchronous Windows process operation on Tokio's blocking pool with
/// a bounded wait so a stuck loader cannot stall an async worker thread.
#[cfg(windows)]
pub async fn run_windows_process_operation<T, F>(timeout: Duration, operation: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> io::Result<T> + Send + 'static,
{
    run_windows_process_operation_before(Instant::now() + timeout, move |_| operation()).await
}

#[cfg(windows)]
pub(crate) async fn run_windows_process_operation_before<T, E, F>(
    deadline: Instant,
    operation: F,
) -> Result<T, E>
where
    T: Send + 'static,
    E: From<io::Error> + Send + 'static,
    F: FnOnce(&WindowsOperation) -> Result<T, E> + Send + 'static,
{
    struct CancelOnDrop {
        cancelled: Arc<std::sync::atomic::AtomicBool>,
        abort: tokio::task::AbortHandle,
    }

    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.cancelled.store(true, Ordering::Release);
            self.abort.abort();
        }
    }

    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let control = WindowsOperation {
        deadline,
        cancelled: Arc::clone(&cancelled),
    };
    control.check()?;
    let observation = crate::process_observation::ProcessObservationContext::current();
    let task = tokio::task::spawn_blocking(move || {
        crate::process_observation::ProcessObservationContext::scope_sync(observation, || {
            control.check()?;
            operation(&control)
        })
    });
    let _cancel = CancelOnDrop {
        cancelled,
        abort: task.abort_handle(),
    };
    tokio::time::timeout_at(deadline, task)
        .await
        .map_err(|_| windows_operation_timeout())?
        .map_err(|error| io::Error::other(format!("Windows process task failed: {error}")))?
}
