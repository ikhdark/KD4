use std::time::Duration;

const INITIAL_DELAY: Duration = Duration::from_millis(200);
const MAX_DELAY: Duration = Duration::from_secs(30);

/// Apply the caller's ceiling before jitter so saturated clients stay spread out.
pub(crate) fn backoff_with_cap(attempt: u64, maximum: Duration) -> Duration {
    codex_http_client::capped_backoff(INITIAL_DELAY, attempt.max(1), maximum.min(MAX_DELAY))
}
