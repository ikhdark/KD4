use crate::telemetry::RequestTelemetry;
use crate::telemetry::RetryBudget;
use codex_http_client::Request;
use codex_http_client::TransportError;
use rand::RngExt;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

/// Longest self-imposed wait between attempts. Server `Retry-After` advice is
/// a minimum wait and is not capped.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Maximum number of retries after the initial request.
    pub max_retries: u64,
    pub base_delay: Duration,
    pub retry_on: RetryOn,
}

impl RetryPolicy {
    /// Snapshot after entering the zero-based loop attempt. Widen before adding
    /// the initial attempt, so even u64::MAX remains a finite, exact limit.
    pub fn budget(&self, attempt: u64) -> RetryBudget {
        let max_attempts = u128::from(self.max_retries) + 1;
        let attempts_started = u128::from(attempt) + 1;
        RetryBudget { max_attempts, attempts_started,
            attempts_remaining: max_attempts.saturating_sub(attempts_started) }
    }
}

#[derive(Debug, Clone)]
pub struct RetryOn {
    pub retry_429: bool,
    pub retry_5xx: bool,
    pub retry_transport: bool,
}

impl RetryOn {
    /// Returns whether an error from the zero-based `attempt` may be retried.
    pub fn should_retry(&self, err: &TransportError, attempt: u64, max_retries: u64) -> bool {
        if attempt >= max_retries {
            return false;
        }
        match err {
            TransportError::Http { status, .. } => {
                (self.retry_429 && status.as_u16() == 429)
                    || (self.retry_5xx && status.is_server_error())
            }
            TransportError::Timeout
            | TransportError::ConnectionTimeout
            | TransportError::Connection(_)
            | TransportError::Network(_)
            | TransportError::PreDispatch(_) => self.retry_transport,
            _ => false,
        }
    }

    /// Returns whether a non-idempotent request can be replayed without a
    /// risk of duplicating server-side work.
    pub fn should_retry_non_idempotent(
        &self,
        err: &TransportError,
        attempt: u64,
        max_retries: u64,
    ) -> bool {
        attempt < max_retries
            && self.retry_transport
            && (matches!(
                err,
                TransportError::PreDispatch(_) | TransportError::ConnectionTimeout
            )
                // A failed connection proves only that its own hop was unsent.
                // Replaying the operation also requires proof about the first hop.
                || matches!(err, TransportError::Connection(error) if error.initial_request_not_sent()))
    }
}

/// Computes exponential backoff for a one-based retry number while retaining
/// jitter at the `maximum`. Saturated delays are spread over 90-100% of the
/// ceiling. A retry number of zero returns `base` without jitter.
pub fn capped_backoff(base: Duration, retry_number: u64, maximum: Duration) -> Duration {
    if retry_number == 0 {
        return base.min(maximum);
    }
    let raw = exponential_backoff(base, retry_number);
    let bounded = raw.min(maximum);
    let upper = if raw >= maximum { 1.0 } else { 1.1 };
    let jitter: f64 = rand::rng().random_range(0.9..upper);
    bounded.mul_f64(jitter).min(maximum)
}

/// Treat a provider deadline as an uncapped floor on local retry pacing.
/// Only the added dispersion is optional when there is no room for it.
pub fn paced_retry_deadline(
    now: Instant,
    local_delay: Duration,
    provider_floor: Option<Instant>,
    wait_limit: Option<Instant>,
) -> Instant {
    let local_deadline = now + local_delay;
    let Some(server_floor) = provider_floor.filter(|floor| *floor > local_deadline) else {
        return local_deadline;
    };
    let spread = local_delay
        .mul_f64(0.1)
        .clamp(Duration::from_millis(10), Duration::from_secs(3));
    let jitter = spread.mul_f64(rand::rng().random_range(0.0..1.0));
    server_floor
        .checked_add(jitter)
        .filter(|deadline| wait_limit.is_none_or(|limit| *deadline < limit))
        .unwrap_or(server_floor)
}

fn exponential_backoff(base: Duration, retry_number: u64) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let exponent = u32::try_from(retry_number.saturating_sub(1)).unwrap_or(u32::MAX);
    let nanos = 2u128
        .checked_pow(exponent)
        .and_then(|factor| base.as_nanos().checked_mul(factor))
        .unwrap_or(u128::MAX);
    match u64::try_from(nanos / 1_000_000_000) {
        Ok(seconds) => Duration::new(seconds, (nanos % 1_000_000_000) as u32),
        Err(_) => Duration::MAX,
    }
}

/// Runs an operation once and retries it up to `policy.max_retries` times.
///
/// The operation receives a zero-based attempt index. If all allowed attempts
/// fail, the final underlying error is returned unchanged.
/// Use only for operations whose replay is safe. Otherwise use
/// [`run_with_retry_non_idempotent`]. Local backoff grows exponentially up to
/// 30 seconds per retry. Server advice is an uncapped minimum with bounded
/// extra jitter when it dominates. Callers that need an elapsed-time budget
/// must apply an outer deadline.
pub async fn run_with_retry<T, F, Fut>(
    policy: RetryPolicy,
    make_req: impl FnMut() -> Request,
    op: F,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    run_with_retry_observed(policy, make_req, op, None).await
}

pub async fn run_with_retry_observed<T, F, Fut>(
    policy: RetryPolicy,
    mut make_req: impl FnMut() -> Request,
    op: F,
    telemetry: Option<&dyn RequestTelemetry>,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    let mut attempt = 0;
    loop {
        let req = make_req();
        if let Some(telemetry) = telemetry {
            telemetry.on_retry_budget(policy.budget(attempt));
        }
        match op(req, attempt).await {
            Ok(resp) => return Ok(resp),
            Err(err)
                if policy
                    .retry_on
                    .should_retry(&err, attempt, policy.max_retries) =>
            {
                let retry_number = attempt + 1;
                let now = Instant::now();
                let local_delay = capped_backoff(policy.base_delay, retry_number, MAX_RETRY_DELAY);
                let deadline = paced_retry_deadline(
                    now,
                    local_delay,
                    err.retry_after().map(|advice| advice.deadline()),
                    None,
                );
                observe_retry_wait(telemetry, attempt, &err, deadline).await;
                attempt = retry_number;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Runs a non-idempotent operation, replaying only failures that are proven to
/// have happened before transport dispatch.
pub async fn run_with_retry_non_idempotent<T, F, Fut>(
    policy: RetryPolicy,
    make_req: impl FnMut() -> Request,
    op: F,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    run_with_retry_non_idempotent_observed(policy, make_req, op, None).await
}

pub async fn run_with_retry_non_idempotent_observed<T, F, Fut>(
    policy: RetryPolicy,
    mut make_req: impl FnMut() -> Request,
    op: F,
    telemetry: Option<&dyn RequestTelemetry>,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    let mut attempt = 0;
    loop {
        let req = make_req();
        if let Some(telemetry) = telemetry {
            telemetry.on_retry_budget(policy.budget(attempt));
        }
        match op(req, attempt).await {
            Ok(resp) => return Ok(resp),
            Err(err)
                if policy.retry_on.should_retry_non_idempotent(
                    &err,
                    attempt,
                    policy.max_retries,
                ) =>
            {
                let retry_number = attempt + 1;
                let deadline = Instant::now()
                    + capped_backoff(policy.base_delay, retry_number, MAX_RETRY_DELAY);
                observe_retry_wait(telemetry, attempt, &err, deadline).await;
                attempt = retry_number;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn observe_retry_wait(
    telemetry: Option<&dyn RequestTelemetry>,
    attempt: u64,
    error: &TransportError,
    deadline: Instant,
) {
    struct WaitGuard<'a> {
        telemetry: Option<&'a dyn RequestTelemetry>,
        attempt: u64,
        start: Instant,
        completed: bool,
    }
    impl Drop for WaitGuard<'_> {
        fn drop(&mut self) {
            if let Some(telemetry) = self.telemetry {
                telemetry.on_retry_wait_finished(
                    self.attempt, self.start.elapsed(), self.completed,
                );
            }
        }
    }
    if let Some(telemetry) = telemetry {
        telemetry.on_retry_scheduled(
            attempt, error, deadline.saturating_duration_since(Instant::now()),
        );
    }
    let mut guard = WaitGuard {
        telemetry,
        attempt,
        start: Instant::now(),
        completed: false,
    };
    tokio::time::sleep_until(deadline).await;
    guard.completed = true;
}
