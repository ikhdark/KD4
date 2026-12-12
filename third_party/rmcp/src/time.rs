//! Clock and formatting helpers.
//!
//! These keep the exact output that rmcp has always produced, so switching the
//! underlying date-time library does not change any timestamp or message text.

use jiff::{Timestamp, fmt::temporal::DateTimePrinter, tz::Offset};

/// The current time as an RFC 3339 string, for example
/// `2025-01-12T15:00:58.123+00:00`.
pub(crate) fn now_rfc3339() -> String {
    rfc3339(Timestamp::now())
}

/// Milliseconds since the Unix epoch.
#[cfg(feature = "request-state")]
pub(crate) fn now_unix_millis() -> i64 {
    Timestamp::now().as_millisecond()
}

/// Formats `timestamp` in UTC with a `+00:00` offset and 0, 3, 6 or 9
/// fractional digits, whichever is the shortest that is exact.
fn rfc3339(timestamp: Timestamp) -> String {
    let nanos = timestamp.subsec_nanosecond();
    let digits = if nanos == 0 {
        0
    } else if nanos % 1_000_000 == 0 {
        3
    } else if nanos % 1_000 == 0 {
        6
    } else {
        9
    };
    DateTimePrinter::new()
        .precision(Some(digits))
        .timestamp_with_offset_to_string(&timestamp, Offset::UTC)
}

/// Displays a duration in ISO 8601 form, such as `PT30S` or `PT1.5S`.
///
/// A zero duration displays as `P0D`, as do durations longer than
/// `i64::MAX` milliseconds.
#[cfg(any(feature = "client", feature = "server"))]
pub(crate) struct Iso8601Duration(pub(crate) std::time::Duration);

#[cfg(any(feature = "client", feature = "server"))]
impl std::fmt::Display for Iso8601Duration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const MAX_SECS: u64 = (i64::MAX / 1_000) as u64;
        const MAX_SUBSEC_NANOS: u32 = (i64::MAX % 1_000) as u32 * 1_000_000;

        let secs = self.0.as_secs();
        let nanos = self.0.subsec_nanos();
        let too_long = secs > MAX_SECS || (secs == MAX_SECS && nanos > MAX_SUBSEC_NANOS);
        if self.0.is_zero() || too_long {
            return f.write_str("P0D");
        }
        write!(f, "PT{secs}")?;
        if nanos > 0 {
            let mut fraction = nanos;
            let mut digits = 9;
            while fraction.is_multiple_of(10) {
                fraction /= 10;
                digits -= 1;
            }
            write!(f, ".{fraction:0digits$}")?;
        }
        f.write_str("S")
    }
}
