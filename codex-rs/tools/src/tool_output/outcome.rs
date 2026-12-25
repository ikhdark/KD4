//! Owns the outcome words of a tool result.

use codex_utils_output_truncation::OutputOutcome;
use serde::Deserialize;
use serde::Serialize;

/// Typed result state used by model-output projection.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputOutcome {
    Success,
    Failure,
    TimedOut,
    /// Execution is still live and can be resumed by the host.
    Yielded,
    Skipped,
}

impl ToolOutputOutcome {
    pub const fn from_success(success: bool) -> Self {
        if success { Self::Success } else { Self::Failure }
    }

    /// Live executions use the success budget, not a terminal success verdict.
    pub const fn for_output_limit(self) -> OutputOutcome {
        match self {
            Self::Success | Self::Yielded => OutputOutcome::Success,
            Self::Failure => OutputOutcome::Failure,
            Self::TimedOut => OutputOutcome::TimedOut,
            Self::Skipped => OutputOutcome::Skipped,
        }
    }

    /// The projection envelope uses "timeout"; durable logging uses "timed_out".
    pub const fn projection_label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::TimedOut => "timeout",
            Self::Yielded => "yielded",
            Self::Skipped => "skipped",
        }
    }
}

/// Why a tool result could not exercise the requested capability.
///
/// A skipped result is non-success, but only `BlockingRequiredOperation`
/// constitutes failure evidence for the sampling governor.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputSkipDisposition {
    Deferred,
    Suppressed,
    NotApplicable,
    BlockingRequiredOperation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolOutputOutcomeContext {
    pub outcome: ToolOutputOutcome,
    pub skip_disposition: Option<ToolOutputSkipDisposition>,
}

impl ToolOutputOutcomeContext {
    pub const fn new(outcome: ToolOutputOutcome) -> Self {
        Self {
            outcome,
            skip_disposition: None,
        }
    }

    pub const fn skipped(disposition: Option<ToolOutputSkipDisposition>) -> Self {
        Self {
            outcome: ToolOutputOutcome::Skipped,
            skip_disposition: disposition,
        }
    }
}
