//! Command-owner facts, shared by live output, retained receipts and Code Mode.
//! A semantic result is neither proof of output custody nor a passing check.
use serde_json::Value;
use std::time::Duration;

use crate::status::wire_status;

/// Starts the diagnostic of a process that Windows ended abnormally.
pub const ENVIRONMENT_CRASH_PREFIX: &str = "environment_crash: ";

/// Silence window before a normal command can yield its live handle.
pub const DEFAULT_COMMAND_STALL_TIMEOUT_MS: u64 = 60_000;

/// Keep snapshot, terminal bookkeeping and acknowledgement inside the manager's
/// budget, separate from both the observation window and transport headroom.
pub const OUTPUT_FINALIZATION_RESERVE: Duration = Duration::from_millis(250);
/// Leave time to return a yielded handle through dispatch and transport
/// before a nested call reaches its wrapper's hard deadline.
pub const NESTED_POLL_MARGIN: Duration = Duration::from_millis(2_000);

wire_status!(ExecObservationReason {
    NoOutputObserved => "no_output_observed",
});

wire_status!(GroupWaitMode {
    Any => "any",
    All => "all",
});

impl Default for GroupWaitMode {
    fn default() -> Self {
        Self::All
    }
}

// Group observations are not per-process outcomes or collection receipts.
wire_status!(GroupWaitStatus {
    Completed => "completed",
    TimedOut => "timed_out",
    DeadlineExceeded => "deadline_exceeded",
    Cancelled => "cancelled",
});

wire_status!(ValidationReceiptStatus {
    Reused => "reused",
    Unvalidated => "unvalidated",
});

wire_status!(DependencyCoverage {
    Complete => "complete",
});

wire_status!(CommandResult {
    NoMatch => "no_match",
    Differences => "differences_found",
    FormatDifferences => "format_differences",
    PartialPaths => "partial_paths",
});

wire_status!(RecoveryScope {
    DisplayGaps => "display_gaps",
    RetainedCommandLog => "retained_command_log",
    RetainedArtifactMayOverlapDisplay => "retained_artifact_may_overlap_display",
    CollectorScopeMayOverlapDisplay => "collector_scope_may_overlap_display",
});

pub use codex_protocol::items::ExecShutdownStatus;

wire_status!(ExecutionState {
    Running => "running",
    Exited => "exited",
    Unknown => "unknown",
    NotStarted => "not_started",
});

impl ExecutionState {
    pub fn observed(exited: bool, has_handle: bool) -> Self {
        match (exited, has_handle) {
            (true, _) => Self::Exited,
            (false, true) => Self::Running,
            (false, false) => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandExit {
    Unknown,
    Zero,
    SearchMiss,
    Differences,
    Failure,
}

impl CommandExit {
    /// Inputs are owner classifications, never inferred from a shell's code alone.
    pub fn classify(code: Option<i64>, search_no_match: bool, outcome: Option<CommandResult>) -> Self {
        match code {
            None => Self::Unknown,
            Some(0) => Self::Zero,
            Some(1) if search_no_match => Self::SearchMiss,
            Some(1) if outcome == Some(CommandResult::Differences) => Self::Differences,
            Some(_) => Self::Failure,
        }
    }

    pub fn from_receipt(
        code: Option<i64>,
        miss: bool,
        result: Option<CommandResult>,
        success: Option<bool>,
    ) -> Self {
        Self::classify(code, miss, result.filter(|_| success == Some(true)))
    }

    pub fn expected_nonzero(self) -> bool {
        matches!(self, Self::SearchMiss | Self::Differences)
    }

    pub fn success(self) -> Option<bool> {
        match self {
            Self::Unknown => None,
            Self::Zero | Self::SearchMiss | Self::Differences => Some(true),
            Self::Failure => Some(false),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CommandOutcome {
    pub exit: CommandExit,
    pub result: Option<CommandResult>,
    pub exited: bool,
    pub has_handle: bool,
    pub drained: Option<bool>,
    pub failure: bool,
    pub shutdown: Option<ExecShutdownStatus>,
    pub pending: bool,
}

impl CommandOutcome {
    /// Project a wire receipt without treating a missing flag as affirmative proof.
    pub fn from_receipt(state: &Value) -> Self {
        let shutdown = state.pointer("/session_capabilities/shutdown")
            .filter(|status| !status.is_null())
            .or_else(|| state.get("shutdown").filter(|status| !status.is_null()))
            .map(|status| status.as_str().and_then(ExecShutdownStatus::from_wire)
                .unwrap_or(ExecShutdownStatus::ShutdownUncertain));
        let result = state["outcome"].as_str().and_then(CommandResult::from_wire);
        let unverified = state["completion_recovered"] == true && state["success"].is_null()
            && shutdown != Some(ExecShutdownStatus::ShutdownConfirmed);
        Self {
            exit: if unverified {
                CommandExit::Unknown
            } else {
                CommandExit::from_receipt(
                    state["exit_code"].as_i64(),
                    state["search_no_match"] == true,
                    result,
                    state["success"].as_bool(),
                )
            },
            result,
            exited: state["execution_state"] == ExecutionState::Exited.as_str() && state["process_exited"] == true,
            has_handle: !state["session_id"].is_null(),
            drained: state["output_drained"].as_bool(),
            failure: state["success"] == false || !state["error"].is_null()
                || !state["tool_failure"].is_null(),
            shutdown,
            pending: state.get("pending_deferred_completions")
                .is_some_and(|pending| !pending.as_array().is_some_and(Vec::is_empty)),
        }
    }

    pub fn shutdown_pending(self) -> bool {
        self.shutdown.is_some_and(ExecShutdownStatus::is_pending)
    }

    pub fn closed(self) -> bool {
        self.exited && !self.has_handle
    }

    pub fn cancelled(self) -> bool {
        self.closed() && self.shutdown == Some(ExecShutdownStatus::ShutdownConfirmed)
    }

    /// Process verdict only. Drain, exact delivery and pending work are independent.
    pub fn success(self) -> Option<bool> {
        if self.failure {
            Some(false)
        } else if !self.exited || self.shutdown.is_some() {
            None
        } else {
            self.exit.success()
        }
    }

    /// Control acknowledgment does not certify the cancelled command.
    pub fn control_succeeded(self) -> bool {
        !self.failure && (self.cancelled() || self.success() == Some(true))
    }

    pub fn settled_success(self) -> bool {
        self.closed() && self.drained != Some(false) && !self.pending && self.success() == Some(true)
    }

    pub fn validation_passed(self) -> Option<bool> {
        if !self.closed() {
            return None;
        }
        if self.cancelled() {
            return Some(false);
        }
        self.success().map(|success| success && self.exit == CommandExit::Zero)
    }
}
