//! Owns recorded source inspections and the evidence references that receipts cite.

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;

use crate::AttemptId;

/// What a required-evidence entry starts with when it names a file to inspect.
pub(crate) const INSPECTION_PREFIX: &str = "inspect:";

/// Lexical spelling only. An inspection names a file, never the repository root.
fn is_normalized_repository_relative_file(path: &str) -> bool {
    !path.contains(['\0', '\\'])
        && path.trim() == path
        && !path.starts_with('~')
        && path.as_bytes().get(1) != Some(&b':')
        && path.split('/').all(|component| !matches!(component, "" | "." | ".."))
}

pub fn inspection_path(requirement: &str) -> Option<&str> {
    requirement
        .strip_prefix(INSPECTION_PREFIX)
        .filter(|path| is_normalized_repository_relative_file(path))
}

/// New inspection contracts require a literal, usable Windows filename.
pub fn is_inspection_requirement(requirement: &str) -> bool {
    inspection_path(requirement).is_some_and(|path| path.split('/')
        .all(codex_utils_absolute_path::ordinary_windows_component_is_safe))
}

/// One complete source read of an attempt. Partial and failed reads are never recorded.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ValidationCall {
    pub call_id: String,
    pub attempt_id: AttemptId,
    /// The exact inspect:path requirement that the read belongs to.
    pub command_summary: String,
    pub evidence: ValidationEvidence,
    pub recorded_at: DateTime<Utc>,
}

impl ValidationCall {
    /// Whether the record is an intact read of the file that it names. Freshness
    /// and the meaning of the source are not part of this.
    pub fn is_intact_inspection(&self) -> bool {
        let read = &self.evidence.validation_result;
        read.version == SourceInspectionResult::VERSION
            && read.call_id == self.call_id
            && inspection_path(&self.command_summary) == Some(read.path.as_str())
            && read.source_sha256.len() == 64
            && read.source_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
}

/// Host-only preparation for a complete local source read. It is not proof
/// until the producer finishes. It does not verify workspace freshness.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceInspectionStart {
    /// Canonical acquisition target for recovery; not workspace freshness proof.
    pub(crate) canonical_path: std::path::PathBuf,
    pub(crate) attempt_id: AttemptId,
    pub(crate) path: String,
}

impl SourceInspectionStart {
    pub fn canonical_path(&self) -> &std::path::Path {
        &self.canonical_path
    }
    pub fn matches_attempt(&self, attempt_id: AttemptId) -> bool {
        self.attempt_id == attempt_id
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceInspectionResult {
    pub(crate) version: u8,
    pub(crate) call_id: String,
    pub(crate) path: String,
    pub(crate) source_sha256: String,
    pub(crate) bytes: u64,
}

impl SourceInspectionResult {
    pub(crate) const VERSION: u8 = 1;
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ValidationEvidence {
    pub validation_result: SourceInspectionResult,
}

/// Names a recorded source inspection: the native file reader delivered a complete, hash-bound
/// snapshot, without establishing semantic inspection, correctness, or freshness.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CriterionEvidenceRef {
    pub call_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CriterionAssessment {
    pub criterion_id: String,
    pub satisfied: bool,
    pub reason: String,
}