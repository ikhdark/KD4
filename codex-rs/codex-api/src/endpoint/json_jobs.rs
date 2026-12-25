//! Owns the bounded blocking lanes for JSON encoding or decoding.

use bytes::Bytes;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::error::ApiError;

// Keep ordinary metadata responses inline. Large JSON jobs share one bound so
// endpoint concurrency cannot turn spawn_blocking into an unbounded CPU queue.
const INLINE_JSON_RESPONSE_BYTES: usize = 64 * 1024;

static ENDPOINT_JSON_JOBS: Semaphore = Semaphore::const_new(2);

// A dispatch frame proven to fit this size is encoded in its own short lane, so
// a continuation does not queue behind bulk serialization or response parsing.
// A small job stops once it has produced this much output; anything larger
// still runs under the bulk bound above.
pub(in crate::endpoint) const SMALL_JSON_REQUEST_BYTES: usize = INLINE_JSON_RESPONSE_BYTES;

static SMALL_JSON_JOBS: Semaphore = Semaphore::const_new(2);

struct JsonJob<T>(JoinHandle<T>);

impl<T> Drop for JsonJob<T> {
    fn drop(&mut self) {
        // Discard queued work on cancellation. A started blocking task cannot be
        // interrupted, so it must hold admission until it actually returns.
        self.0.abort();
    }
}

pub(in crate::endpoint) async fn run_blocking_json<T, F>(prepare: impl FnOnce() -> F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
{
    run_json_job(&ENDPOINT_JSON_JOBS, prepare).await
}

/// Runs work the caller bounds to [`SMALL_JSON_REQUEST_BYTES`] of output. The
/// work reports `None` when its input is larger; the caller then submits it to
/// [`run_blocking_json`].
pub(in crate::endpoint) async fn run_small_blocking_json<T, F>(
    prepare: impl FnOnce() -> F,
) -> Result<Option<T>, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<Option<T>, ApiError> + Send + 'static,
{
    run_json_job(&SMALL_JSON_JOBS, prepare).await
}

async fn run_json_job<T, F>(
    jobs: &'static Semaphore,
    prepare: impl FnOnce() -> F,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
{
    let permit = jobs
        .acquire()
        .await
        .map_err(|_| ApiError::Stream("endpoint JSON semaphore closed".into()))?;
    let work = prepare();
    let mut job = JsonJob(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    }));
    (&mut job.0)
        .await
        .map_err(|error| ApiError::Stream(format!("endpoint JSON worker failed: {error}")))?
}

pub(in crate::endpoint) async fn process_json_response<T: Send + 'static>(
    body: Bytes,
    parse: impl FnOnce(Bytes) -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    if body.len() <= INLINE_JSON_RESPONSE_BYTES {
        parse(body)
    } else {
        run_blocking_json(move || move || parse(body)).await
    }
}
