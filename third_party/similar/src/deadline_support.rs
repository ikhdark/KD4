use core::time::Duration;

// Keep the public Instant alias on bare Wasm even without a supported clock.
#[cfg(all(feature = "std", not(feature = "wasm32_web_time")))]
pub use std::time::Instant;

/// WASM (browser) specific instant type.
///
/// This type is only available when the `wasm32_web_time` feature is enabled.  In that
/// case this is an alias for [`web_time::Instant`].
#[cfg(feature = "wasm32_web_time")]
pub use web_time::Instant;

#[cfg(not(any(feature = "std", feature = "wasm32_web_time")))]
pub type Instant = ();

#[cfg(any(
    feature = "wasm32_web_time",
    all(feature = "std", not(all(target_family = "wasm", target_os = "unknown")))
))]
fn now() -> Option<Instant> {
    Some(Instant::now())
}

#[cfg(not(any(
    feature = "wasm32_web_time",
    all(feature = "std", not(all(target_family = "wasm", target_os = "unknown")))
)))]
fn now() -> Option<Instant> {
    None
}

/// Checks if a deadline was exceeded.
pub fn deadline_exceeded(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| now().is_some_and(|now| now > deadline))
}

/// Converts a duration into a deadline.
#[allow(unused)]
pub fn duration_to_deadline(add: Duration) -> Option<Instant> {
    #[cfg(any(feature = "std", feature = "wasm32_web_time"))]
    return now()?.checked_add(add);

    #[cfg(not(any(feature = "std", feature = "wasm32_web_time")))]
    None
}
