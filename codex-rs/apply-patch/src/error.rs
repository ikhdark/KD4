//! Typed failures and bounded mismatch diagnostics shared by preflight and publication.

use std::fmt;

use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::PathUriParseError;
use serde::Serialize;
use thiserror::Error;

use crate::AppliedPatchDelta;
use crate::ParseError;
use crate::PatchByteIdentity;
use crate::SourceHashRef;

#[derive(Debug, Error, PartialEq)]
pub enum ApplyPatchError {
    #[error(transparent)]
    ParseError(#[from] ParseError),
    #[error(transparent)]
    IoError(#[from] IoError),
    /// An unbound source or move destination could not be decoded as patch text.
    #[error("{0}")]
    NonUtf8(String),
    /// Error that occurs while computing replacements when applying patch chunks
    #[error("{0}")]
    ComputeReplacements(String),
    /// A revision guard no longer matches. Retry receipts replay the same
    /// guards, so only a fresh reconciled patch can recover.
    #[error("{0}")]
    RevisionGuardMismatch(String),
    /// Preflight found several independent conflicts against one source
    /// snapshot. `report` is the same aggregated text a `ComputeReplacements`
    /// failure carried before, so model-facing output is unchanged; the typed
    /// mismatches are retained alongside it so a retry receipt can still name
    /// the observed source instead of forcing a separate re-read.
    #[error("{report}")]
    MultiplePatchConflicts {
        report: String,
        mismatches: Vec<PatchContextMismatch>,
        revision_guard_mismatch: bool,
    },
    /// Generic preflight failures retain endpoint attribution without changing
    /// their validation classification or implying that a write was attempted.
    #[error("{error}")]
    PreflightRejected {
        #[source]
        error: Box<ApplyPatchError>,
        rejected: Vec<PreflightEndpointFailure>,
        guard_conflicts: Option<crate::RevisionGuardConflicts>,
    },
    /// A patch chunk did not match, with bounded context from the exact source
    /// snapshot observed by the confined patch runtime when safely available.
    #[error(transparent)]
    PatchContextMismatch(#[from] PatchContextMismatch),
    /// A patch path could not be resolved as a path URI.
    #[error(transparent)]
    PathUri(#[from] PathUriParseError),
}

#[derive(Debug, PartialEq)]
pub struct PreflightEndpointFailure {
    pub hunk_index: usize,
    pub destination: bool,
    pub observed: Option<PatchByteIdentity>,
}

fn stale_revision(
    form: &str,
    path: impl std::fmt::Display,
    expected: &SourceHashRef,
    current: &str,
) -> String {
    format!(
        "{form} revision guard failed for {path}: expected {expected}, current {current}. \
        Re-read and reconcile before submitting a fresh patch."
    )
}

impl ApplyPatchError {
    pub(crate) fn text_read_error(context: String, source: std::io::Error) -> Self {
        if let Some(error) = source.get_ref().and_then(|err| err.downcast_ref::<std::string::FromUtf8Error>()) {
            Self::NonUtf8(format!("{context}: {error}"))
        } else {
            Self::IoError(IoError { context, source })
        }
    }

    pub(crate) fn stale_chunk_revision(
        form: &str,
        path: &PathUri,
        expected: &SourceHashRef,
        current: &str,
    ) -> Self {
        Self::RevisionGuardMismatch(stale_revision(form, path.inferred_native_path_string(), expected, current))
    }

    pub fn primary_error(&self) -> &Self {
        match self {
            Self::PreflightRejected { error, .. } => error.primary_error(),
            _ => self,
        }
    }

    /// Only file-guard observations, never synthetic revisions from chained hunks.
    pub fn revision_guard_conflicts(&self) -> Option<&crate::RevisionGuardConflicts> {
        match self {
            Self::PreflightRejected { guard_conflicts, .. } => guard_conflicts.as_ref(),
            _ => None,
        }
    }
    /// Ordered mismatch evidence, independent of endpoint rejection attribution.
    pub fn context_mismatches(&self) -> &[PatchContextMismatch] {
        match self.primary_error() {
            Self::PatchContextMismatch(mismatch) => std::slice::from_ref(mismatch),
            Self::MultiplePatchConflicts { mismatches, .. } => mismatches,
            _ => &[],
        }
    }

    /// A retry of the retained patch cannot succeed without reconciling its source revision.
    pub fn is_revision_guard_mismatch(&self) -> bool {
        match self.primary_error() {
            Self::RevisionGuardMismatch(_) => true,
            Self::MultiplePatchConflicts { revision_guard_mismatch, .. } => *revision_guard_mismatch,
            Self::PatchContextMismatch(mismatch) => mismatch.kind == PatchContextMismatchKind::StaleRange,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchContextMismatchKind {
    ContextNotFound,
    ExpectedLinesNotFound,
    AmbiguousMatch,
    IndentationMismatch,
    RemovedLineMismatch,
    MalformedRange,
    RangeOutOfBounds,
    RangeOrderMismatch,
    StaleRange,
    RangeOldLinesMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PatchCandidateLocation {
    pub line_start: usize,
    pub line_end: usize,
    pub advisory_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PatchContextMismatch {
    pub kind: PatchContextMismatchKind,
    pub hunk_ordinal: usize,
    pub chunk_ordinal: usize,
    pub canonical_path: String,
    pub current_content_sha256: String,
    /// Zero when no safe diagnostic excerpt is available.
    pub current_line_start: usize,
    pub current_line_end: usize,
    pub current_excerpt: String,
    pub expected_excerpt: String,
    /// The codex-range hash as supplied: a lowercase hex prefix (at least 12
    /// characters) or the full hash, never the revision identity.
    pub expected_source_sha256: Option<String>,
    pub candidate_locations: Vec<PatchCandidateLocation>,
    pub message: String,
    /// The earlier hunk for the same file whose in-memory result this hunk
    /// edits; the current lines and hash then describe that result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edits_result_of_hunk: Option<usize>,
}

impl fmt::Display for PatchContextMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.expected_excerpt.is_empty() {
            writeln!(formatter, "Expected excerpt (bounded):\n{}", self.expected_excerpt)?;
        }
        if let Some(hash) = &self.expected_source_sha256 {
            writeln!(formatter, "Expected source sha256: {hash}")?;
        }
        if !self.candidate_locations.is_empty() {
            writeln!(formatter, "Nearby candidate locations (advisory only; no guessed application): {}",
                self.candidate_locations.iter().map(|candidate|
                    format!("{}-{}", candidate.line_start, candidate.line_end))
                    .collect::<Vec<_>>().join(", "))?;
        }
        write!(
            formatter,
            "PatchContextMismatch: {}\nFile: {}\nHunk {}, chunk {}",
            self.message, self.canonical_path, self.hunk_ordinal, self.chunk_ordinal,
        )?;
        if self.current_line_start == 0 {
            return write!(
                formatter,
                " (sha256: {}). Current excerpt unavailable; read the target region before retrying.",
                self.current_content_sha256
            );
        }
        write!(
            formatter,
            ". Current lines {}-{} (sha256: {}):\n{}",
            self.current_line_start,
            self.current_line_end,
            self.current_content_sha256,
            self.current_excerpt,
        )
    }
}

impl std::error::Error for PatchContextMismatch {}

impl From<std::io::Error> for ApplyPatchError {
    fn from(err: std::io::Error) -> Self {
        ApplyPatchError::IoError(IoError {
            context: "I/O error".to_string(),
            source: err,
        })
    }
}

impl From<&std::io::Error> for ApplyPatchError {
    fn from(err: &std::io::Error) -> Self {
        std::io::Error::new(err.kind(), err.to_string()).into()
    }
}

#[derive(Debug, Error)]
#[error("{context}: {source}")]
pub struct IoError {
    pub(crate) context: String,
    #[source]
    pub(crate) source: std::io::Error,
}

impl PartialEq for IoError {
    fn eq(&self, other: &Self) -> bool {
        self.context == other.context && self.source.to_string() == other.source.to_string()
    }
}

/// A failed patch application together with the textual mutations that were
/// definitely committed before the failure was observed.
#[derive(Debug, Error)]
#[error("{error}")]
pub struct ApplyPatchFailure {
    #[source]
    error: ApplyPatchError,
    // Boxed so every `Result<AppliedPatchDelta, ApplyPatchFailure>` stays small.
    delta: Box<AppliedPatchDelta>,
}

impl ApplyPatchFailure {
    pub(super) fn new(error: ApplyPatchError, delta: AppliedPatchDelta) -> Self {
        Self {
            error,
            delta: Box::new(delta),
        }
    }

    pub(super) fn without_delta(error: ApplyPatchError) -> Self {
        Self::new(error, AppliedPatchDelta::empty())
    }

    pub fn into_parts(self) -> (ApplyPatchError, AppliedPatchDelta) {
        (self.error, *self.delta)
    }
}
