use rand::RngExt;
use std::time::Duration;
use tokio::time::Instant;

/// Computes exponential backoff for a one-based retry number while retaining
/// jitter at the `maximum`. Saturated delays are spread over 90-100% of the
/// ceiling. A retry number of zero returns `base` without jitter.
pub fn capped_backoff(base: Duration, retry_number: u64, maximum: Duration) -> Duration {
    if retry_number == 0 {
        return base.min(maximum);
    }
    let raw = exponential_backoff(base, retry_number);
    let bounded = raw.min(maximum);
    let nanos = bounded.as_nanos();
    let lower = nanos - nanos / 10;
    let upper = (nanos + nanos / 10).min(maximum.as_nanos());
    duration_from_nanos(if lower < upper {
        rand::rng().random_range(lower..upper)
    } else {
        lower
    })
}

/// Treat a provider deadline as an uncapped floor on local retry pacing.
/// An unrepresentable local delay saturates to the latest representable
/// instant. `wait_limit` constrains only the extra provider jitter.
pub fn paced_retry_deadline(
    now: Instant,
    local_delay: Duration,
    provider_floor: Option<Instant>,
    wait_limit: Option<Instant>,
) -> Instant {
    let local_deadline = saturating_deadline(now, local_delay);
    let Some(server_floor) = provider_floor.filter(|floor| *floor > local_deadline) else {
        return local_deadline;
    };
    let spread = (local_delay / 10).clamp(Duration::from_millis(10), Duration::from_secs(3));
    let latest = saturating_deadline(server_floor, spread);
    let latest = wait_limit.map_or(latest, |limit| latest.min(limit));
    let headroom = latest.saturating_duration_since(server_floor).as_nanos();
    if headroom == 0 {
        return server_floor;
    }
    server_floor
        .checked_add(duration_from_nanos(rand::rng().random_range(0..headroom)))
        .unwrap_or(server_floor)
}

pub(super) fn saturating_deadline(now: Instant, delay: Duration) -> Instant {
    if let Some(deadline) = now.checked_add(delay) {
        return deadline;
    }

    // Slow path for inputs near the platform's Instant representation limit.
    let mut valid = 0;
    let mut invalid = delay.as_nanos();
    let mut latest = now;
    while invalid - valid > 1 {
        let midpoint = valid + (invalid - valid) / 2;
        if let Some(deadline) = now.checked_add(duration_from_nanos(midpoint)) {
            latest = deadline;
            valid = midpoint;
        } else {
            invalid = midpoint;
        }
    }
    latest
}

fn duration_from_nanos(nanos: u128) -> Duration {
    Duration::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    )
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
