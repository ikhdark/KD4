//! Owns turn clock samples in nanoseconds with their saturating unit conversions.

use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

pub(super) const NANOS_PER_MILLISECOND: u128 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeSample {
    pub monotonic_ns: u128,
    pub wall_unix_ms: i64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ClockSample {
    pub(super) time: TimeSample,
}

#[derive(Debug, Default)]
pub(super) struct SystemTurnClock;

impl SystemTurnClock {
    pub(super) fn domain_id(&self) -> Option<&str> {
        Some(codex_protocol::timing::process_clock_domain_id())
    }
    pub(super) fn sample(&self) -> ClockSample {
        ClockSample {
            time: TimeSample {
                monotonic_ns: codex_protocol::timing::process_monotonic_ns(),
                wall_unix_ms: now_unix_timestamp_ms(),
            },
        }
    }
}

pub(crate) fn add_saturating(target: &mut u128, value: u128, saturation_count: &mut u32) {
    if target.checked_add(value).is_none() {
        *saturation_count = saturation_count.saturating_add(1);
    }
    *target = target.saturating_add(value);
}

pub(super) fn duration_from_nanos(nanos: u128) -> Duration {
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// Encode a turn-clock offset for measurement evidence.
pub(super) fn evidence_seconds(nanos: u128) -> f64 {
    nanos as f64 / 1e9
}

/// Recover the offset [`evidence_seconds`] encoded, saturating at `u64::MAX`.
pub(super) fn evidence_nanos(seconds: f64) -> Option<u64> {
    (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1e9).round() as u64)
}

pub(super) fn u128_to_u64_ms(nanos: u128) -> u64 {
    u64::try_from(nanos / NANOS_PER_MILLISECOND).unwrap_or(u64::MAX)
}

pub(super) fn u128_to_i64_ms(nanos: u128) -> i64 {
    i64::try_from(nanos / NANOS_PER_MILLISECOND).unwrap_or(i64::MAX)
}

pub fn now_unix_timestamp_ms() -> i64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}
