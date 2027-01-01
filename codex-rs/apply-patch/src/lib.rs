//! Parse and preflight an edit against a source revision before publishing any changes.
//! Errors describe the failed input; the manifest accounts for endpoints actually changed.

mod approval_diff;
mod committed_delta;
mod counted_replace;
mod edit;
mod error;
mod execution;
mod json_edit;
mod manifest;
mod parser;
mod placeholder;
mod preflight;
mod rust_macro;
mod seek_sequence;
mod source_hash;
mod streaming_parser;
mod transaction;
mod unique_anchor;
mod verified_action;

use std::io;
use std::pin::Pin;

use anyhow::Result;
use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use edit::mismatch::PATCH_MISMATCH_MAX_BYTES;
use edit::mismatch::PATCH_MISMATCH_MAX_LINES;
pub use error::ApplyPatchError;
pub use error::ApplyPatchFailure;
pub use error::IoError;
pub use error::PatchCandidateLocation;
pub use error::PatchContextMismatch;
pub use error::PatchContextMismatchKind;
pub use error::PreflightEndpointFailure;
pub use execution::UNCHANGED_SUMMARY;
use execution::apply_hunks_with_verified_action;
pub use parser::ADD_FILE_MARKER;
pub use parser::BEGIN_PATCH_MARKER;
pub use parser::CHANGE_CONTEXT_MARKER;
pub use parser::COUNTED_REPLACE_FORM;
pub use parser::DELETE_FILE_MARKER;
pub use parser::EMPTY_CHANGE_CONTEXT_MARKER;
pub use parser::END_PATCH_MARKER;
pub use parser::EOF_MARKER;
pub use parser::EXACT_TEXT_MARKER;
pub use parser::EXPECT_MARKER;
pub use parser::GUARD_ENDPOINT_FIELD;
pub use parser::GUARD_FILE_MARKER;
pub use parser::GUARD_OBJECT_FIELD;
pub use parser::MOVE_TO_MARKER;
pub use parser::UPDATE_FILE_MARKER;
pub use parser::Hunk;
pub use parser::FileRevisionGuard;
pub use parser::ParseError;
pub use parser::UpdateFileChunk;
pub use parser::UpdateLineKind;
pub use parser::parse_patch;
use preflight::MAX_CONFLICT_BYTES;
use preflight::PreflightConflicts;
pub use preflight::RevisionGuardConflicts;
pub use preflight::endpoints::mutation_continuity_identity;
pub use preflight::verify_apply_patch_args;
pub use source_hash::SourceHashRef;

pub use manifest::PatchByteIdentity;
pub use manifest::PatchFileOutcome;
pub use manifest::PatchManifestEntry;
pub use manifest::PatchManifestOperation;
pub use manifest::PatchManifestRole;
pub use approval_diff::ApplyPatchFileUpdate;
pub use approval_diff::approval_diff;
pub use committed_delta::AppliedPatchChange;
pub use committed_delta::AppliedPatchDelta;
pub use committed_delta::AppliedPatchEndpoint;
pub use committed_delta::AppliedPatchEndpoints;
pub use committed_delta::AppliedPatchFileChange;
pub use committed_delta::AppliedPatchWriteReceipt;
pub use committed_delta::MergedFile;
pub use verified_action::ApplyPatchAction;
pub use verified_action::ApplyPatchFileChange;
use approval_diff::AppliedPatch;
use execution::print_summary_header;
use execution::print_update;
use verified_action::prepared_request_sha256;

// Keep the original tracing target when reporting abandoned parent cleanup.
const PATCH_LOG_TARGET: &str = module_path!();

/// A patch body and its parsed hunks, guards, and context.
#[derive(Debug, PartialEq)]
pub struct ApplyPatchArgs {
    pub patch: String,
    pub hunks: Vec<Hunk>,
    pub revision_guards: Vec<FileRevisionGuard>,
}

/// Finds the text of an earlier revision of a file by the hash that a patch names. A patch whose
/// revision is known can be merged with what changed since.
pub type ReadRevision = fn(&PathUri, &SourceHashRef) -> Option<std::sync::Arc<str>>;

/// One file with its text before and after a whole patch; `None` where it does not exist.
pub struct PublishedFile<'a> {
    pub path: &'a PathUri,
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
}

/// A policy can veto the files a patch would publish, including rebased updates.
/// Its first argument is the patch's working directory.
pub type PublicationPolicy = for<'a> fn(
    &'a PathUri,
    Vec<PublishedFile<'a>>,
) -> Pin<Box<dyn Future<Output = Option<&'static str>> + Send + 'a>>;

/// Execute the verified destructive preimages, rather than selecting a newer
/// delete/destination baseline when approval or scheduling took time.
pub async fn apply_checked_patch_with_cancellation(
    action: &ApplyPatchAction,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
    fs: &dyn ExecutorFileSystem,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    policy: PublicationPolicy,
) -> Result<AppliedPatchDelta, ApplyPatchFailure> {
    check_patch_cancelled(is_cancelled).map_err(ApplyPatchFailure::without_delta)?;
    if action.prepared_request_sha256 != prepared_request_sha256(&action.patch, &action.cwd) {
        return Err(ApplyPatchFailure::without_delta(ApplyPatchError::ComputeReplacements(
            "patch input or working directory changed after verification; verify a fresh patch".into(),
        )));
    }
    apply_hunks_with_verified_action(
        &action.prepared_hunks, &action.prepared_guards, &action.cwd,
        stdout, stderr, fs, is_cancelled, action, policy,
    ).await
}

fn check_patch_cancelled(is_cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), ApplyPatchError> {
    if is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Patch application cancelled before the next operation").into());
    }
    Ok(())
}
