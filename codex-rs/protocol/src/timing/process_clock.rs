//! Owns the process-wide monotonic clock domain.

use std::sync::OnceLock;
use std::time::Instant;

pub(super) fn process_clock() -> &'static (String, Instant) {
    static CLOCK: OnceLock<(String, Instant)> = OnceLock::new();
    CLOCK.get_or_init(|| (uuid::Uuid::new_v4().to_string(), Instant::now()))
}

pub fn process_clock_domain_id() -> &'static str {
    &process_clock().0
}

pub fn process_monotonic_ns() -> u128 {
    process_clock().1.elapsed().as_nanos()
}

/// Convert a captured host instant into the existing process clock domain.
/// An observation predating that domain is unavailable, never clamped to zero.
pub fn process_monotonic_ns_at(observed_at: Instant) -> Option<u128> {
    observed_at
        .checked_duration_since(process_clock().1)
        .map(|value| value.as_nanos())
}
