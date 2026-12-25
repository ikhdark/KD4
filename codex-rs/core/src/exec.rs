//! What a command launch needs in every owner: expiration, exit codes, drain limit and live deltas.

mod captured;
mod expiration;
mod output_delta_limit;
mod output_deltas;

pub(crate) use codex_code_mode::command_outcome::DEFAULT_COMMAND_STALL_TIMEOUT_MS;
pub use expiration::DEFAULT_EXEC_COMMAND_TIMEOUT_MS;
pub use expiration::ExecExpiration;
pub use expiration::ExecExpirationOutcome;
pub(crate) use captured::CapturedCommand;
pub(crate) use output_deltas::OutputDeltas;

/// Conventional timeout exit code.
pub const EXEC_TIMEOUT_EXIT_CODE: i32 = 124;
/// Conventional exit code of an interrupted command.
pub(crate) const EXEC_CANCELLED_EXIT_CODE: i32 = 130;

// Normally both pipes close once the child terminates. A grandchild that inherited them can hold
// them open for ever, so reading after the end of the child has this limit.
pub const IO_DRAIN_TIMEOUT_MS: u64 = 2_000; // 2 s should be plenty for local pipes
