//! Owns duration metrics that distinguish finished work from abandoned work.

use std::time::Instant;

use anyhow::Result;

use crate::runtime::emit_duration;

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
pub(crate) struct McpDuration<const N: usize> {
    metric: &'static str,
    start: Instant,
    tags: [(&'static str, &'static str); N],
    outcome: DurationOutcome,
}

impl<const N: usize> McpDuration<N> {
    pub(crate) fn new(metric: &'static str, tags: [(&'static str, &'static str); N]) -> Self {
        Self {
            metric,
            start: Instant::now(),
            tags,
            outcome: DurationOutcome::Cancelled,
        }
    }

    pub(crate) fn finish<T, E>(mut self, result: &Result<T, E>) {
        self.outcome = if result.is_ok() { DurationOutcome::Success } else { DurationOutcome::Error };
    }
}

impl<const N: usize> Drop for McpDuration<N> {
    fn drop(&mut self) {
        let mut tags = self.tags.to_vec();
        tags.push(("outcome", self.outcome.as_str()));
        emit_duration(self.metric, self.start.elapsed(), &tags);
    }
}
