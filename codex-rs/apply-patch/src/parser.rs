//! Parse native patch bodies into hunks and revision guards.
//!
//! The model-facing Lark rules live in `tools/src/builtin_specs/apply_patch.lark`;
//! `tools/src/builtin_specs/apply_patch_spec.rs` supplies the start rule.
//! The handler resolves operation IDs and retained retries before parsing the
//! patch body, which also accepts whitespace around its boundary markers.
use std::path::Path;
use std::path::PathBuf;

use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::PathUriParseError;
use thiserror::Error;

use crate::ApplyPatchArgs;
use crate::SourceHashRef;
use crate::streaming_parser::PatchParts;
use crate::streaming_parser::StreamingPatchParser;

pub const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
pub const END_PATCH_MARKER: &str = "*** End Patch";
pub const ADD_FILE_MARKER: &str = "*** Add File: ";
pub const DELETE_FILE_MARKER: &str = "*** Delete File: ";
pub const UPDATE_FILE_MARKER: &str = "*** Update File: ";
pub const MOVE_TO_MARKER: &str = "*** Move to: ";
pub const GUARD_FILE_MARKER: &str = "*** Guard File: ";
/// Separate the fields of an `Expect:` line after the revision.
pub const GUARD_OBJECT_FIELD: &str = " object:";
pub const GUARD_ENDPOINT_FIELD: &str = " endpoint:";
pub const EXPECT_MARKER: &str = "*** Expect: ";
pub const EOF_MARKER: &str = "*** End of File";
pub const CHANGE_CONTEXT_MARKER: &str = "@@ ";
pub const EMPTY_CHANGE_CONTEXT_MARKER: &str = "@@";
/// Opens the one-line exact body of an Add File hunk.
pub const EXACT_TEXT_MARKER: &str = "@@ codex-text ";

/// The descriptor names that may follow `@@ ` in an Update File hunk.
pub(crate) const RANGE_FORM: &str = "codex-range";
pub const COUNTED_REPLACE_FORM: &str = "codex-replace";
pub(crate) const ANCHOR_FORM: &str = "codex-anchor";
pub(crate) const EXACT_ANCHOR_FORM: &str = "codex-anchor-exact";
pub(crate) const JSON_FORM: &str = "codex-json";

/// What follows `form` in a chunk's context when the chunk uses that form.
pub(crate) fn form_arguments<'a>(context: &'a str, form: &str) -> Option<&'a str> {
    context.strip_prefix(form)?.strip_prefix(' ')
}

/// Shared bound for stdin, argument, and in-process patch inputs.
pub(crate) const MAX_PATCH_INPUT_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn patch_input_limit_error() -> ParseError {
    InvalidPatchError(format!(
        "PATCH input exceeds the {MAX_PATCH_INPUT_BYTES}-byte limit"
    ))
}

#[derive(Debug, PartialEq, Error, Clone)]
pub enum ParseError {
    #[error("invalid patch: {0}")]
    InvalidPatchError(String),
    #[error("invalid hunk at line {line_number}, {message}")]
    InvalidHunkError { message: String, line_number: usize },
}
use ParseError::*;

impl ParseError {
    pub(crate) fn invalid_first_line() -> Self {
        InvalidPatchError(format!("The first line of the patch must be '{BEGIN_PATCH_MARKER}'"))
    }

    pub(crate) fn invalid_last_line() -> Self {
        InvalidPatchError(format!("The last line of the patch must be '{END_PATCH_MARKER}'"))
    }
}

/// A patch-wide precondition on raw file bytes, or on the path being absent.
/// `expected_sha256` may be a hash prefix; compare it only with `matches`.
#[derive(Debug, PartialEq, Clone)]
pub struct FileRevisionGuard {
    pub path: PathBuf,
    pub expected_sha256: Option<SourceHashRef>,
    /// Ledger inversions must publish to this regular endpoint without following links.
    pub endpoint: Option<PathUri>,
    pub object: Option<String>,
}

#[derive(Debug, PartialEq, Clone)]
#[allow(clippy::enum_variant_names)]
pub enum Hunk {
    AddFile {
        path: PathBuf,
        contents: String,
    },
    DeleteFile {
        path: PathBuf,
    },
    UpdateFile {
        path: PathBuf,
        move_path: Option<PathBuf>,

        /// Chunks should be in order, i.e. the `change_context` of one chunk
        /// should occur later in the file than the previous chunk.
        chunks: Vec<UpdateFileChunk>,
    },
}

impl Hunk {
    /// Whether this hunk carries an explicit exact-site guard.
    pub fn has_exact_anchor(&self) -> bool {
        matches!(self, Self::UpdateFile { chunks, .. }
            if chunks.iter().any(crate::unique_anchor::is_exact_chunk))
    }

    pub fn resolve_path(&self, cwd: &PathUri) -> Result<PathUri, PathUriParseError> {
        cwd.join(&self.source_path().to_string_lossy())
    }

    /// Path named by the file header, before any move.
    pub fn source_path(&self) -> &Path {
        match self {
            Self::AddFile { path, .. } | Self::DeleteFile { path } | Self::UpdateFile { path, .. } => path,
        }
    }

    fn move_path(&self) -> Option<&Path> {
        match self {
            Self::UpdateFile { move_path, .. } => move_path.as_deref(),
            Self::AddFile { .. } | Self::DeleteFile { .. } => None,
        }
    }

    /// Returns the path affected by this hunk, using the move destination for rename hunks.
    pub fn path(&self) -> &Path {
        self.move_path().unwrap_or_else(|| self.source_path())
    }

    pub(crate) fn resolve_move_path(&self, cwd: &PathUri) -> Result<Option<PathUri>, PathUriParseError> {
        self.move_path().map(|path| cwd.join(&path.to_string_lossy())).transpose()
    }

    /// Only adds and moves need a destination preimage and possible parent creation.
    pub(crate) fn resolve_destination(&self, cwd: &PathUri) -> Result<Option<PathUri>, PathUriParseError> {
        match self {
            Self::AddFile { .. } => self.resolve_path(cwd).map(Some),
            Self::UpdateFile { .. } | Self::DeleteFile { .. } => self.resolve_move_path(cwd),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateFileChunk {
    /// A source line immediately preceding the chunk, or a revision-bound
    /// `codex-range`, `codex-replace`, `codex-json`, or `codex-anchor` descriptor,
    /// or a site-guarded `codex-anchor-exact` descriptor.
    /// A textual anchor is not a containing scope.
    pub change_context: Option<String>,

    /// A contiguous block of lines that should be replaced with `new_lines`.
    /// With a textual `change_context`, `old_lines` normally must immediately
    /// follow it; a unique exact anchor may cross up to eight blank lines.
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
    /// Original marker intent, retained because equal repeated lines can have
    /// different physical endings. Empty for legacy programmatic chunks.
    pub line_kinds: Vec<UpdateLineKind>,

    /// If set to true, `old_lines` must occur at the end of the source file.
    /// (Tolerance around trailing newlines should be encouraged.)
    pub is_end_of_file: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateLineKind { Context, BareBlank, Add, Remove }

// Preserve the existing logical-text equality contract. Marker provenance is
// used by application, not by callers comparing logical parser representations.
impl PartialEq for UpdateFileChunk {
    fn eq(&self, other: &Self) -> bool {
        self.change_context == other.change_context && self.old_lines == other.old_lines
            && self.new_lines == other.new_lines && self.is_end_of_file == other.is_end_of_file
    }
}

/// Parse the native patch body with its begin and end markers.
pub fn parse_patch(patch: &str) -> Result<ApplyPatchArgs, ParseError> {
    let (patch, (hunks, revision_guards)) = parse_patch_parts(patch)?;
    Ok(ApplyPatchArgs {
        hunks,
        revision_guards,
        patch: patch.to_owned(),
    })
}

/// Parse while keeping the normalized patch text borrowed.
fn parse_patch_parts(patch: &str) -> Result<(&str, PatchParts), ParseError> {
    if patch.len() > MAX_PATCH_INPUT_BYTES {
        return Err(patch_input_limit_error());
    }
    // Keep CRLF bytes intact: the streaming parser strips exactly one CR.
    let patch = patch.trim();
    let first = patch.split('\n').next();
    let last = patch.rsplit('\n').next();
    check_start_and_end_lines_strict(first.as_ref(), last.as_ref())?;
    let mut parser = StreamingPatchParser::default();
    parser.push_delta_in_place(patch)?;
    Ok((patch, parser.into_parts()?))
}

fn check_start_and_end_lines_strict(
    first_line: Option<&&str>,
    last_line: Option<&&str>,
) -> Result<(), ParseError> {
    let first_line = first_line.map(|line| line.trim());
    let last_line = last_line.map(|line| line.trim());

    match (first_line, last_line) {
        (Some(first), Some(last)) if first == BEGIN_PATCH_MARKER && last == END_PATCH_MARKER => {
            Ok(())
        }
        (Some(first), _) if first != BEGIN_PATCH_MARKER => Err(ParseError::invalid_first_line()),
        _ => Err(ParseError::invalid_last_line()),
    }
}
