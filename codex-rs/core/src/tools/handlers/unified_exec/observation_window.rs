//! Owns how long a command call observes its process before handing back a live handle.

use super::arguments::ExecCommandArgs;
use crate::unified_exec::MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;

pub(in crate::tools::handlers) const DEFAULT_WRITE_STDIN_YIELD_TIME_MS: u64 = 250;

impl ExecCommandArgs {
    /// For work that can take long and stay silent, unless the caller chose its own limits.
    pub(super) fn allow_long_run(&mut self) {
        if !self.yield_time_requested {
            self.yield_time_ms = crate::unified_exec::MAX_YIELD_TIME_MS;
        }
        if !self.stall_timeout_requested {
            self.stall_timeout_ms = None;
        }
    }

    /// Keep the search handback notice tied to the window actually selected,
    /// not to a duration that a caller could also have requested explicitly.
    pub(super) fn observation_window(&self, nested: bool, plain_search: bool) -> (u64, bool) {
        if !nested || self.yield_time_requested {
            (self.yield_time_ms, false)
        } else if self.pipe_stdin {
            // A silent reader cannot progress until the caller has this handle.
            (crate::unified_exec::MIN_YIELD_TIME_MS, false)
        } else if self.tty {
            (self.yield_time_ms.max(NESTED_EXEC_YIELD_TIME_MS), false)
        } else if plain_search {
            (NESTED_SEARCH_EXEC_YIELD_TIME_MS, true)
        } else {
            (NESTED_NONINTERACTIVE_EXEC_YIELD_TIME_MS, false)
        }
    }
}

pub(in crate::tools::handlers) fn default_exec_yield_time_ms() -> u64 {
    2_000
}

/// Interactive nested commands retain their short observation window.
pub(in crate::tools::handlers) const NESTED_EXEC_YIELD_TIME_MS: u64 = 10_000;

/// An awaiting cell already owns noninteractive work. Use the same bounded
/// window as its terminal polls instead of requiring the model to write a
/// polling loop. Explicit yields still allow deliberate background work.
pub(in crate::tools::handlers) const NESTED_NONINTERACTIVE_EXEC_YIELD_TIME_MS: u64 =
    crate::tools::code_mode::NESTED_DEFAULT_POLL.as_millis() as u64;

/// A plain `rg` search ends within seconds unless it was aimed at a tree too
/// large to scan (887 recorded searches: p99 4 s, and the only three past
/// 30 s never finished usefully). Under the build-sized window above such a
/// search held its whole cell for minutes. Hand it back with its live handle
/// and partial output so the cell continues; nothing is terminated.
pub(in crate::tools::handlers) const NESTED_SEARCH_EXEC_YIELD_TIME_MS: u64 = 30_000;

pub(super) fn owner_wait_yield_time_ms(
    chars: &str,
    requested_yield_time_ms: Option<u64>,
    nested: bool,
) -> u64 {
    if chars.is_empty() {
        // Omitted deadlines favor unattended waits. The process manager permits
        // a short empty poll only when output is pending; otherwise it floors
        // the requested wait at five seconds.
        // A nested poll must still return before its code-mode cell yields.
        requested_yield_time_ms.unwrap_or(if nested {
            u64::try_from(crate::tools::code_mode::NESTED_DEFAULT_POLL.as_millis())
                .unwrap_or(MAX_BACKGROUND_TERMINAL_TIMEOUT_MS)
        } else {
            MAX_BACKGROUND_TERMINAL_TIMEOUT_MS
        })
    } else {
        requested_yield_time_ms.unwrap_or(crate::tools::handlers::unified_exec::DEFAULT_WRITE_STDIN_YIELD_TIME_MS)
    }
}
