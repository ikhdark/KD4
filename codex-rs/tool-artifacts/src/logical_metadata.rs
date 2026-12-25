//! Owns the on-disk description of a logical artifact family.

use std::path::Path;
use std::path::PathBuf;

use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalToolResultKind;
use codex_tools::ToolProjectionSection;
use serde::Deserialize;
use serde::Serialize;

use super::status::HistoricalAuthenticity;

pub(super) const LOGICAL_ARTIFACT_METADATA_VERSION: u8 = 1;

pub(super) const LOGICAL_ARTIFACT_TRANSACTION_EXTENSION: &str = "transaction";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct LogicalArtifactSegment {
    pub(crate) index: u32,
    pub(crate) range: CanonicalByteRange,
}

fn known_capture_complete() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct LogicalArtifactMetadata {
    pub(crate) version: u8,
    pub(crate) artifact_id: String,
    pub(crate) canonical_kind: CanonicalToolResultKind,
    pub(crate) canonical_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) retained_sha256: Option<String>,
    pub(crate) canonical_bytes: u64,
    pub(crate) retained_bytes: u64,
    // Persisted logical metadata authenticates canonical completeness; a raw
    // log without it cannot establish whether producer output was lost.
    #[serde(default = "known_capture_complete")]
    pub(crate) capture_complete: bool,
    pub(crate) complete: bool,
    pub(crate) unavailable_ranges: Vec<CanonicalByteRange>,
    pub(crate) json_pointers: CanonicalJsonIndex,
    pub(crate) sections: Vec<ToolProjectionSection>,
    pub(crate) line_starts: Vec<u64>,
    pub(crate) segments: Vec<LogicalArtifactSegment>,
}

impl LogicalArtifactMetadata {
    // The loader validates the logical format version. Version zero is the
    // legacy raw observation with no producer-time authentication.
    pub(super) fn authenticity(&self) -> HistoricalAuthenticity {
        if self.version == 0 {
            HistoricalAuthenticity::Unverified
        } else {
            HistoricalAuthenticity::Authenticated
        }
    }

    // Coverage alone does not authenticate a snapshot or bind a caller's expected length.
    pub(super) fn coverage_complete(&self) -> bool {
        self.capture_complete && self.complete && self.unavailable_ranges.is_empty()
    }
}

pub(super) fn logical_metadata_path(path: &Path) -> PathBuf {
    path.with_extension("meta.json")
}

pub(super) fn logical_segment_path(path: &Path, index: u32) -> PathBuf {
    if index == 0 {
        path.to_path_buf()
    } else {
        path.with_extension(format!("segment-{index:06}"))
    }
}

pub(super) fn logical_transaction_path(path: &Path) -> PathBuf {
    path.with_extension(LOGICAL_ARTIFACT_TRANSACTION_EXTENSION)
}
