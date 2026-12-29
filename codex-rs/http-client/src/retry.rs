//! Owns the retry loop of one HTTP operation and which failures it may replay.

mod pacing;

pub use self::pacing::capped_backoff;
pub use self::pacing::paced_retry_deadline;
use crate::request::Request;
use crate::error::TransportError;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

/// Longest self-imposed wait between attempts. Server `Retry-After` advice is
/// a minimum wait and is not capped.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Retries after the initial request, for every HTTP operation.
const MAX_RETRIES: u64 = 4;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(200);

/// Returns whether an idempotent request may be sent again after this error.
/// Throttling is left to the caller, which honors its longer advice.
fn is_replayable(err: &TransportError) -> bool {
    match err {
        TransportError::Http { status, .. } => status.is_server_error(),
        TransportError::Timeout
        | TransportError::ConnectionTimeout
        | TransportError::Connection(_)
        | TransportError::Network(_)
        | TransportError::PreDispatch(_) => true,
        _ => false,
    }
}

/// Returns whether a non-idempotent request can be replayed without a
/// risk of duplicating server-side work.
fn is_replayable_non_idempotent(err: &TransportError) -> bool {
    matches!(
        err,
        TransportError::PreDispatch(_) | TransportError::ConnectionTimeout
    )
        // A failed connection proves only that its own hop was unsent.
        // Replaying the operation also requires proof about the first hop.
        || matches!(err, TransportError::Connection(error) if error.initial_request_not_sent())
}

/// Runs an operation once and retries it up to [`MAX_RETRIES`] times.
///
/// The operation receives a zero-based attempt index. If all allowed attempts
/// fail, the final underlying error is returned unchanged.
/// Use only for operations whose replay is safe. Otherwise use
/// [`run_with_retry_non_idempotent`]. Local backoff grows exponentially up to
/// 30 seconds per retry. Server advice is an uncapped minimum with bounded
/// extra jitter when it dominates.
///
/// Do not discard an authoritative failure to wait for a retry that cannot
/// start before `cutoff`. The caller still bounds in-flight work.
pub async fn run_with_retry_until<T, F, Fut>(
    make_req: impl FnMut() -> Request,
    op: F,
    cutoff: Instant,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    run_retry_loop(make_req, op, Some(cutoff), is_replayable).await
}

// Only the replay predicate differs. Non-idempotent operations reject all HTTP
// responses, so they never reach the provider-advice path.
async fn run_retry_loop<T, F, Fut>(
    mut make_req: impl FnMut() -> Request,
    op: F,
    cutoff: Option<Instant>,
    replayable: fn(&TransportError) -> bool,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    let mut attempt = 0;
    loop {
        match op(make_req(), attempt).await {
            Ok(resp) => return Ok(resp),
            Err(err) if attempt < MAX_RETRIES && replayable(&err) => {
                let retry_after = err.retry_after();
                if retry_after.is_some_and(codex_network_types::RetryAfter::is_out_of_range) {
                    // An unbounded owner must not sleep to an approximate floor and retry early.
                    return Err(err);
                }
                let retry_number = attempt + 1;
                let now = Instant::now();
                let local_delay = capped_backoff(RETRY_BASE_DELAY, retry_number, MAX_RETRY_DELAY);
                let deadline = paced_retry_deadline(
                    now,
                    local_delay,
                    retry_after.map(codex_network_types::RetryAfter::deadline),
                    None,
                );
                if cutoff.is_some_and(|end| deadline >= end) {
                    return Err(err);
                }
                tokio::time::sleep_until(deadline).await;
                // A delayed wakeup may have spent the remaining budget.
                if cutoff.is_some_and(|end| Instant::now() >= end) {
                    return Err(err);
                }
                attempt = retry_number;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Runs a non-idempotent operation, replaying only failures that are proven to
/// have happened before transport dispatch.
pub async fn run_with_retry_non_idempotent<T, F, Fut>(
    make_req: impl FnMut() -> Request,
    op: F,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    run_retry_loop(make_req, op, None, is_replayable_non_idempotent).await
}
