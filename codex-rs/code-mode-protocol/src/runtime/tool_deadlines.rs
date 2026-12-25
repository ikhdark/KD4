//! Owns the deadline applied to one nested tool call.

/// Hard deadline applied to a single nested tool call when the host supplies no
/// per-cell default. A host-supplied default must still leave room for the
/// longest wait its own tools can be asked to perform.
pub const DEFAULT_TOOL_TIMEOUT_MS: u64 = 60_000;

/// Ceiling for both the per-cell default and an explicit per-call
/// `{timeout_ms}` override.
pub const MAX_TOOL_TIMEOUT_MS: u64 = 30 * 60 * 1_000;

/// Leave dispatch/transport time around a deadline owned by the invoked tool.
pub const NESTED_TOOL_TIMEOUT_GRACE_MS: u64 = 15_000;

/// A sibling command can hold the workspace through its full silence
/// window. Budget for its handback, not the potentially much longer poll.
pub const WORKSPACE_HANDOFF_MS: u64 =
    crate::command_outcome::DEFAULT_COMMAND_STALL_TIMEOUT_MS + NESTED_TOOL_TIMEOUT_GRACE_MS;

pub fn workspace_read_admission_ms(native_name: &str) -> Option<u64> {
    matches!(native_name, "read_file" | "list_files").then_some(WORKSPACE_HANDOFF_MS)
}

pub fn tool_owned_timeout_with_grace(timeout_ms: u64) -> u64 {
    let extended = timeout_ms.saturating_add(NESTED_TOOL_TIMEOUT_GRACE_MS);
    if extended > MAX_TOOL_TIMEOUT_MS {
        // The tool still enforces its deadline. Do not substitute an earlier
        // wrapper cutoff when its wait exceeds the explicit wrapper option cap.
        0
    } else {
        extended.max(DEFAULT_TOOL_TIMEOUT_MS)
    }
}
