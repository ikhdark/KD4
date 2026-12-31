//! Per-selection LF coordinates over the exact bytes used by the selector.
//! Keep persisted dense metadata unchanged. For newline-dense snapshots
//! store only cumulative LF counts, shared across this batch's lookups.
use std::sync::OnceLock;

use tokio_util::sync::CancellationToken;

use crate::canonical::metadata::MAX_CANONICAL_LINE_OFFSETS;
use crate::{LogicalArtifactMetadata, ReadToolOutputError, ToolOutputSelector, check_selection_cancelled};

pub(crate) struct SelectorSource<'a> {
    pub metadata: &'a LogicalArtifactMetadata,
    pub snapshot: &'a [u8],
    // Repeated missing indices on one array need only one count per batch.
    pub array_counts: std::cell::RefCell<std::collections::BTreeMap<u64, usize>>,
    // prefix[i] counts line breaks before block i. The final LF terminates
    // the last line, never an additional empty line.
    prefix: &'a [usize],
    block: usize,
}

impl<'a> SelectorSource<'a> {
    pub(crate) fn new(
        metadata: &'a LogicalArtifactMetadata,
        snapshot: &'a [u8],
        selectors: &[ToolOutputSelector],
        checkpoints: &'a OnceLock<Vec<usize>>,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Self, ReadToolOutputError> {
        let block = snapshot.len().div_ceil(MAX_CANONICAL_LINE_OFFSETS - 1).max(1024);
        let mut source = Self { metadata, snapshot, prefix: &[], block, array_counts: Default::default() };
        if metadata.line_starts.is_empty() && selectors.iter().any(|selector| matches!(
            selector, ToolOutputSelector::Lines { .. } | ToolOutputSelector::Search { .. }
        )) {
            source.prefix = if let Some(counts) = checkpoints.get() {
                counts
            } else {
                let input = &snapshot[..snapshot.len().saturating_sub(1)];
                let mut counts = Vec::with_capacity(input.len().div_ceil(block) + 1);
                counts.push(0);
                let mut count = 0;
                for chunk in input.chunks(block) {
                    check_selection_cancelled(cancellation)?;
                    count += memchr::memchr_iter(b'\n', chunk).count();
                    counts.push(count);
                }
                checkpoints.get_or_init(|| counts)
            };
        }
        Ok(source)
    }

    pub(crate) fn line_count(&self) -> usize {
        self.prefix.last().map_or(self.metadata.line_starts.len(), |count| count + 1)
    }

    // Zero-based start index, matching the dense metadata's indexing.
    pub(crate) fn line_start(&self, index: usize) -> Option<u64> {
        if self.prefix.is_empty() {
            return self.metadata.line_starts.get(index).copied();
        }
        if index == 0 {
            return Some(0);
        }
        let next = self.prefix.partition_point(|&count| count < index);
        if next == self.prefix.len() {
            return None;
        }
        let start = (next - 1) * self.block;
        let end = (start + self.block).min(self.snapshot.len());
        let skip = index - self.prefix[next - 1] - 1;
        memchr::memchr_iter(b'\n', &self.snapshot[start..end]).nth(skip)
            .map(|at| (start + at + 1) as u64)
    }

    // One-based line containing this byte, including a terminating LF.
    pub(crate) fn line_at(&self, offset: u64) -> usize {
        if self.prefix.is_empty() {
            return self.metadata.line_starts.partition_point(|&start| start <= offset).max(1);
        }
        let end = (offset as usize).min(self.snapshot.len().saturating_sub(1));
        let block = end / self.block;
        1 + self.prefix[block] + memchr::memchr_iter(b'\n', &self.snapshot[block * self.block..end]).count()
    }
}
