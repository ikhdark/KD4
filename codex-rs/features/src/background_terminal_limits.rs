//! Owns the limits for waiting on a background terminal.

/// Minimum configurable ceiling for background write_stdin waits.
pub const MIN_EMPTY_YIELD_TIME_MS: u64 = 5_000;

/// Default maximum background terminal wait.
pub const DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS: u64 = 300_000;
