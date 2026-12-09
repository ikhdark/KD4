//! Server retry advice captured once so passing an error between callers does not restart it.

use http::HeaderMap;
use http::header::RETRY_AFTER;
use std::time::Duration;
use std::time::SystemTime;
use tokio::time::Instant;

/// Parses delay seconds or an HTTP date without requiring a representable deadline.
/// Callers capture `now` at receipt and retain their own monotonic receipt time.
pub fn parse_retry_after_delay(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse().ok().map(Duration::from_secs)
    } else {
        httpdate::parse_http_date(value)
            .ok()
            .map(|date| date.duration_since(now).unwrap_or_default())
    }
}

/// The earliest time a server advised making a follow-up request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryAfter {
    deadline: Instant,
    out_of_range: bool,
}

impl RetryAfter {
    /// Captures an interval measured from receipt of the server's advice.
    pub fn from_delay(delay: Duration) -> Option<Self> {
        Instant::now().checked_add(delay).map(Self::at_deadline)
    }

    /// Prefer valid native `retry-after-ms` advice to standard `Retry-After`.
    /// An invalid native value falls back to standard seconds or an HTTP date.
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        Self::from_headers_at(headers, Instant::now())
    }

    /// Reads relative advice against the original monotonic receipt time.
    /// An HTTP date instead uses the current wall/monotonic clock relationship.
    pub fn from_headers_at(headers: &HeaderMap, received_at: Instant) -> Option<Self> {
        headers
            .get("retry-after-ms")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| parse_decimal_delay(value, 1_000_000))
            .map(|delay| Self::from_delay_at(delay, received_at))
            .or_else(|| Self::from_header_at(headers.get(RETRY_AFTER)?.to_str().ok()?, received_at))
    }

    /// Reads a `Retry-After` value, including values carried inside a streamed error.
    pub fn from_header(value: &str) -> Option<Self> {
        Self::from_header_at(value, Instant::now())
    }

    fn from_header_at(value: &str, received_at: Instant) -> Option<Self> {
        if let Some(delay) = parse_decimal_delay(value, 1_000_000_000) {
            return Some(Self::from_delay_at(delay, received_at));
        }
        let date = httpdate::parse_http_date(value.trim()).ok()?;
        // Sample wall time first so a scheduling pause cannot shorten the server's deadline.
        let wall_now = SystemTime::now();
        let now = Instant::now();
        Some(Self::from_delay_at(
            date.duration_since(wall_now).unwrap_or_default(),
            now,
        ))
    }

    fn at_deadline(deadline: Instant) -> Self {
        Self {
            deadline,
            out_of_range: false,
        }
    }

    /// Captures relative advice without dropping a floor beyond the platform clock's range.
    pub fn from_delay_at(delay: Duration, received_at: Instant) -> Self {
        if let Some(deadline) = received_at.checked_add(delay) {
            return Self::at_deadline(deadline);
        }

        // Keep a representable lower bound for existing bounded consumers.
        // An unbounded consumer must stop rather than schedule at that bound.
        let mut valid = 0;
        let mut invalid = delay.as_nanos();
        let mut deadline = received_at;
        while invalid - valid > 1 {
            let midpoint = valid + (invalid - valid) / 2;
            if let Some(candidate) = received_at.checked_add(duration_from_nanos(midpoint)) {
                valid = midpoint;
                deadline = candidate;
            } else {
                invalid = midpoint;
            }
        }
        Self {
            deadline,
            out_of_range: true,
        }
    }

    /// Returns the original deadline or a representable lower bound when the
    /// advice exceeds the platform clock range.
    pub fn deadline(self) -> Instant {
        self.deadline
    }

    /// Whether the real deadline lies beyond the representable lower bound.
    pub fn is_out_of_range(self) -> bool {
        self.out_of_range
    }

    /// Returns the remaining delay (or its lower bound), or zero after it expires.
    pub fn remaining_delay(self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

/// Parses a nonnegative plain decimal in the header's units, rounding up at
/// nanosecond resolution. Saturation preserves very large digit strings as
/// advice rather than conflating them with malformed values.
fn parse_decimal_delay(value: &str, nanos_per_unit: u128) -> Option<Duration> {
    let value = value.trim();
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit())
    {
        return None;
    }

    let units = whole.bytes().fold(0u128, |units, byte| {
        units.saturating_mul(10).saturating_add(u128::from(byte - b'0'))
    });
    let mut nanos = units.saturating_mul(nanos_per_unit);
    let mut scale = nanos_per_unit;
    for digit in fraction.bytes() {
        scale /= 10;
        if scale == 0 && digit != b'0' {
            // A nonzero sub-nanosecond tail still sets a minimum.
            nanos = nanos.saturating_add(1);
            break;
        }
        nanos = nanos.saturating_add(u128::from(digit - b'0') * scale);
    }
    Some(duration_from_nanos(nanos))
}

fn duration_from_nanos(nanos: u128) -> Duration {
    match u64::try_from(nanos / 1_000_000_000) {
        Ok(seconds) => Duration::new(seconds, (nanos % 1_000_000_000) as u32),
        Err(_) => Duration::MAX,
    }
}
