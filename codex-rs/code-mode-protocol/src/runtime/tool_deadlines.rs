//! Owns the deadline applied to one nested tool call.

use crate::command_outcome::NESTED_POLL_MARGIN;
use crate::command_outcome::OUTPUT_FINALIZATION_RESERVE;

/// Hard deadline applied to a single nested tool call when the host supplies no
/// per-cell default. A host-supplied default must still leave room for the
/// longest wait its own tools can be asked to perform.
pub const DEFAULT_TOOL_TIMEOUT_MS: u64 = 60_000;

/// Ceiling for both the per-cell default and an explicit per-call
/// `{timeout_ms}` override.
pub const MAX_TOOL_TIMEOUT_MS: u64 = 30 * 60 * 1_000;

/// How long a wait for others to stop editing the checkout lasts if the caller names no limit. They
/// must be quiet for longer than the default deadline of a nested call.
pub const CHECKOUT_EDITS_TIMEOUT_MS: u64 = 300_000;

/// Leave dispatch/transport time around a deadline owned by the invoked tool.
pub const NESTED_TOOL_TIMEOUT_GRACE_MS: u64 = 15_000;

/// A sibling command can hold the workspace through its full silence
/// window. Budget for its handback, not the potentially much longer poll.
pub const WORKSPACE_HANDOFF_MS: u64 =
    crate::command_outcome::DEFAULT_COMMAND_STALL_TIMEOUT_MS + NESTED_TOOL_TIMEOUT_GRACE_MS;

/// How long a patch or a worker's report waits for its turn in the workspace. Nothing has started by
/// then, so waiting repeats no effect, while a refusal leaves finished work to be sent again.
pub const WORKSPACE_WRITE_WAIT_MS: u64 = 300_000;

/// How long a plan change may wait behind the others of its session.
const PLAN_PUBLICATION_WAIT_MS: u64 = 300_000;

pub fn workspace_read_admission_ms(native_name: &str) -> Option<u64> {
    crate::is_workspace_read_name(native_name).then_some(WORKSPACE_HANDOFF_MS)
}

/// What a nested call may spend on waiting for its turn, beside the time for its own work.
pub fn workspace_admission_ms(native_name: &str) -> Option<u64> {
    if native_name == "apply_patch" {
        return Some(WORKSPACE_WRITE_WAIT_MS);
    }
    // Plan changes of a session are published one after the other. Nothing of a waiting one is done yet.
    if native_name == "update_plan" {
        return Some(PLAN_PUBLICATION_WAIT_MS);
    }
    workspace_read_admission_ms(native_name)
}

/// Hard deadline for an explicit `{timeout_ms}`. A tool that hands back live work
/// observes for the whole requested time; its return needs time of its own.
pub fn explicit_tool_timeout(native_name: Option<&str>, timeout_ms: u64) -> u64 {
    let hands_back_live_work = native_name.is_some_and(|name| {
        crate::is_command_name(name)
            || matches!(name, "wait_processes" | "wait_for_file" | "wait_agent")
    });
    if hands_back_live_work {
        let return_time = OUTPUT_FINALIZATION_RESERVE + NESTED_POLL_MARGIN;
        timeout_ms + return_time.as_millis() as u64
    } else {
        timeout_ms
    }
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
