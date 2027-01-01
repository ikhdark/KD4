//! Owns the search adapter for unindexed command logs. It reuses the matcher,
//! coordinates, hydration and pagination of indexed artifacts.

use std::sync::OnceLock;

use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalToolResultKind;
use tokio_util::sync::CancellationToken;

use crate::LogicalArtifactMetadata;
use crate::ToolOutputSelector;
use crate::ToolOutputSelectorResult;
use crate::canonical::metadata::canonical_line_starts;
use crate::selector::line_index::SelectorSource;
use crate::selector::ranges::invalid_selector_result;
use super::SearchBudget;
use super::search_logical_artifact;

/// One observation that the caller bounds and pins. It is no authenticated producer
/// receipt, so its matches do not enter the count cache.
pub(crate) struct CommandSearchSnapshot {
    bytes: Vec<u8>,
    metadata: LogicalArtifactMetadata,
    checkpoints: OnceLock<Vec<usize>>,
}

impl CommandSearchSnapshot {
    pub(crate) fn new(bytes: Vec<u8>, capture_complete: bool) -> Self {
        let metadata = LogicalArtifactMetadata {
            version: 0, artifact_id: String::new(),
            canonical_kind: CanonicalToolResultKind::Bytes,
            canonical_sha256: String::new(), retained_sha256: None,
            canonical_bytes: bytes.len() as u64, retained_bytes: bytes.len() as u64,
            capture_complete, complete: true, unavailable_ranges: Vec::new(),
            json_pointers: CanonicalJsonIndex::default(), sections: Vec::new(),
            line_starts: canonical_line_starts(&bytes).unwrap_or_default(), segments: Vec::new(),
        };
        Self { bytes, metadata, checkpoints: OnceLock::new() }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn select_cancellable(
        &self,
        selector: ToolOutputSelector,
        wire_bytes: usize,
        source_bytes: usize,
        cancellation: Option<&CancellationToken>,
    ) -> ToolOutputSelectorResult {
        let source = match SelectorSource::new(
            &self.metadata, &self.bytes, std::slice::from_ref(&selector), &self.checkpoints, cancellation,
        ) {
            Ok(source) => source,
            Err(error) => return invalid_selector_result(selector, error.for_model()),
        };
        search_logical_artifact(&source, selector, SearchBudget::SelectorBytes(wire_bytes), source_bytes, &[], cancellation)
    }
}
