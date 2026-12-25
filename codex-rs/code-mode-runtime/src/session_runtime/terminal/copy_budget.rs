//! Owns the process-wide budget for copying terminal output.

use tokio::sync::Semaphore;

const TERMINAL_COPY_BYTES_LIMIT: usize = 256 * 1024 * 1024;

static TERMINAL_COPY_BYTES: Semaphore = Semaphore::const_new(TERMINAL_COPY_BYTES_LIMIT);

static TERMINAL_COPY_JOBS: Semaphore = Semaphore::const_new(4);

// Copies on the observation/cancellation path can outlive a dropped waiter.
// Keep their permits in the blocking job, separate from snapshot permits so
// even an unsettled snapshot cannot block the copy needed to report its status.
pub(crate) async fn with_terminal_copy_budget<T: Send + 'static>(
    bytes: usize,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    if bytes <= 64 * 1024 {
        return work();
    }
    let Ok(job) = TERMINAL_COPY_JOBS.acquire().await else {
        unreachable!("terminal copy jobs semaphore is never closed");
    };
    let Ok(bytes) = TERMINAL_COPY_BYTES
        .acquire_many(bytes.min(TERMINAL_COPY_BYTES_LIMIT) as u32)
        .await
    else {
        unreachable!("terminal copy bytes semaphore is never closed");
    };
    tokio::task::spawn_blocking(move || {
        let _permits = (job, bytes);
        work()
    })
    .await
    .unwrap_or_else(|error| panic!("terminal copy worker: {error:?}"))
}
