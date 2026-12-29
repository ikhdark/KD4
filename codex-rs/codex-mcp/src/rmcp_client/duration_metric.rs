//! Owns duration metrics that distinguish finished work from abandoned work.

use std::time::Instant;

use anyhow::Result;

use crate::runtime::emit_duration;

const MCP_TOOLS_FETCH_UNCACHED_ATTEMPT_DURATION_METRIC: &str =
    "codex.mcp.tools.fetch_uncached.attempt.duration_ms";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DurationOutcome {
    Cancelled,
    Success,
    Error,
}

impl DurationOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Success => "success",
            Self::Error => "error",
        }
    }
}

/// An unfinished observer was dropped. Record that separately from terminal
/// errors; neither should disappear from latency accounting.
pub(super) struct ToolListDuration {
    trigger: &'static str,
    start: Instant,
    outcome: DurationOutcome,
}

impl ToolListDuration {
    pub(super) fn new(trigger: &'static str) -> Self {
        Self {
            trigger,
            start: Instant::now(),
            outcome: DurationOutcome::Cancelled,
        }
    }

    pub(super) fn finish<T, E>(mut self, result: &Result<T, E>) {
        self.outcome = if result.is_ok() { DurationOutcome::Success } else { DurationOutcome::Error };
    }
}

impl Drop for ToolListDuration {
    fn drop(&mut self) {
        emit_duration(
            MCP_TOOLS_FETCH_UNCACHED_ATTEMPT_DURATION_METRIC,
            self.start.elapsed(),
            &[("trigger", self.trigger), ("outcome", self.outcome.as_str())],
        );
    }
}
