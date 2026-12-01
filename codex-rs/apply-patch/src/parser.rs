//! This module is responsible for parsing & validating a patch into a list of "hunks".
//! (It does not attempt to actually check that the patch can be applied to the filesystem.)
//!
//! The model-facing Lark rules live in `tools/src/builtin_specs/apply_patch.lark`;
//! `tools/src/builtin_specs/apply_patch_spec.rs` supplies the start rule and optional environment header.
//! This parser also accepts compatibility forms, including leading/trailing
//! whitespace around patch markers and a shell heredoc wrapper.
use crate::ApplyPatchArgs;
use crate::SourceHashRef;
use crate::streaming_parser::PatchParts;
use crate::streaming_parser::StreamingPatchParser;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::PathUriParseError;
use std::path::Path;
use std::path::PathBuf;

use thiserror::Error;

pub(crate) const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
pub(crate) const END_PATCH_MARKER: &str = "*** End Patch";
pub(crate) const ADD_FILE_MARKER: &str = "*** Add File: ";
pub(crate) const DELETE_FILE_MARKER: &str = "*** Delete File: ";
pub(crate) const UPDATE_FILE_MARKER: &str = "*** Update File: ";
pub(crate) const MOVE_TO_MARKER: &str = "*** Move to: ";
pub(crate) const GUARD_FILE_MARKER: &str = "*** Guard File: ";
pub(crate) const EXPECT_MARKER: &str = "*** Expect: ";
pub(crate) const EOF_MARKER: &str = "*** End of File";
pub(crate) const CHANGE_CONTEXT_MARKER: &str = "@@ ";
pub(crate) const EMPTY_CHANGE_CONTEXT_MARKER: &str = "@@";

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

/// A patch-wide precondition on raw file bytes, or on the path being absent.
/// `expected_sha256` may be a hash prefix; compare it only with `matches`.
#[derive(Debug, PartialEq, Clone)]
pub struct FileRevisionGuard {
    pub path: PathBuf,
    pub expected_sha256: Option<SourceHashRef>,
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
        let path = match self {
            Hunk::UpdateFile { path, .. } => path,
            Hunk::AddFile { .. } | Hunk::DeleteFile { .. } => self.path(),
        };
        cwd.join(&path.to_string_lossy())
    }

    /// Returns the path affected by this hunk, using the move destination for rename hunks.
    pub fn path(&self) -> &Path {
        match self {
            Hunk::AddFile { path, .. } => path,
            Hunk::DeleteFile { path } => path,
            Hunk::UpdateFile {
                move_path: Some(path),
                ..
            } => path,
            Hunk::UpdateFile {
                path,
                move_path: None,
                ..
            } => path,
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

/// Parse patches leniently for compatibility with models that wrap patch text
/// in a shell heredoc: `<<EOF`, `<<'EOF'`, or `<<"EOF"`, closed by `EOF`.
pub fn parse_patch(patch: &str) -> Result<ApplyPatchArgs, ParseError> {
    let (patch, (hunks, environment_id, revision_guards)) = parse_patch_parts(patch)?;
    Ok(ApplyPatchArgs {
        hunks,
        revision_guards,
        patch: patch.to_owned(),
        workdir: None,
        environment_id,
    })
}

/// Parse while keeping the normalized patch text borrowed for callers that only
/// need the hunks, such as shell interception's workspace-scope discovery.
pub(crate) fn parse_patch_parts(patch: &str) -> Result<(&str, PatchParts), ParseError> {
    if patch.len() > MAX_PATCH_INPUT_BYTES {
        return Err(patch_input_limit_error());
    }
    // Keep CRLF bytes intact: the streaming parser strips exactly one CR.
    let patch = patch.trim();
    let boundaries = |source: &str| {
        let first = source.split('\n').next();
        let last = source.rsplit('\n').next();
        check_start_and_end_lines_strict(first.as_ref(), last.as_ref())
    };
    let patch = match boundaries(patch) {
        Ok(()) => patch,
        Err(original_error) => {
            let first = patch.split('\n').next().unwrap_or_default();
            let last = patch.rsplit('\n').next().unwrap_or_default();
            if !matches!(first.strip_suffix('\r').unwrap_or(first), "<<EOF" | "<<'EOF'" | "<<\"EOF\"")
                || last.trim() != "EOF"
                || patch.split('\n').take(4).count() < 4
            {
                return Err(original_error);
            }
            // Split/join previously reconstructed this same contiguous
            // byte span, including CR and extra-CR line endings.
            let (Some(start), Some(end)) = (patch.find('\n'), patch.rfind('\n')) else {
                return Err(original_error);
            };
            let inner = &patch[start + 1..end];
            boundaries(inner)?;
            inner
        }
    };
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
        (Some(first), _) if first != BEGIN_PATCH_MARKER => Err(InvalidPatchError(String::from(
            "The first line of the patch must be '*** Begin Patch'",
        ))),
        _ => Err(InvalidPatchError(String::from(
            "The last line of the patch must be '*** End Patch'",
        ))),
    }
}
