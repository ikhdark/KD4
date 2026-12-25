//! Shared network contracts without either HTTP or proxy runtime ancestry.

mod retry_after;

pub use retry_after::RetryAfter;
pub use retry_after::parse_retry_after_delay;
