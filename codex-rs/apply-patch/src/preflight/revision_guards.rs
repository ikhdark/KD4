//! Owns the check that guarded files still have their expected revision.

use std::collections::HashMap;
use std::io;

use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;

use crate::AppliedPatch;
use crate::ApplyPatchError;
use crate::FileRevisionGuard;
use crate::Hunk;
use crate::IoError;
use crate::SourceHashRef;
use crate::check_patch_cancelled;
use crate::edit::mismatch::bounded_expected_lines;
use super::conflict_report::ConflictReport;
use super::endpoints::MutationEndpoints;
use super::endpoints;

fn revision_matches(guard: &FileRevisionGuard, current: Option<&str>) -> bool {
    match (&guard.expected_sha256, current) {
        (Some(expected), Some(hash)) => expected.matches(hash),
        (None, None) => true,
        _ => false,
    }
}

fn prepared_preimage_guard_failed(path: impl std::fmt::Display, expected: &str, actual: &str) -> String {
    format!("Revision guard failed for {path}: expected {expected}, prepared preimage {actual}. No files were changed.")
}

/// Live checks before and after preparation can both see A while the actual
/// preimage is B. Bind guards to that snapshot too, including aliased spellings.
/// Only the root of an update chain observes the physical file.
pub(crate) fn validate_prepared_guards(
    guards: &[FileRevisionGuard],
    endpoints: &MutationEndpoints,
    cwd: &PathUri,
    hunks: &[Hunk],
    prepared: &[Option<AppliedPatch>],
    destinations: &HashMap<PathUri, Option<String>>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), ApplyPatchError> {
    if guards.is_empty() {
        return Ok(());
    }
    let mut preimages = HashMap::new();
    for (index, (hunk, candidate)) in hunks.iter().zip(prepared).enumerate() {
        check_patch_cancelled(is_cancelled)?;
        if endpoints.previous_updates[index].is_none() && let Some(candidate) = candidate {
            let path = hunk.resolve_path(cwd)?;
            preimages.insert(&endpoints.resolved[&path].lease, Some(candidate.original_contents.as_ref()));
        }
    }
    for (path, before) in destinations {
        preimages.insert(&endpoints.resolved[path].lease, before.as_deref());
    }
    for guard in guards {
        check_patch_cancelled(is_cancelled)?;
        let path = cwd.join(&guard.path.to_string_lossy())?;
        let Some(before) = preimages.get(&endpoints.resolved[&path].lease) else {
            continue; // Read-only dependency, checked separately against the filesystem.
        };
        let hash = before.map(|text| hex::encode(Sha256::digest(text.as_bytes())));
        if !revision_matches(guard, hash.as_deref()) {
            return Err(ApplyPatchError::RevisionGuardMismatch(prepared_preimage_guard_failed(path.inferred_native_path_string(), guard.expected_sha256.as_ref().map_or("absent", SourceHashRef::as_str), hash.as_deref().unwrap_or("absent"))));
        }
    }
    Ok(())
}

fn reread_guard_files(failures: impl std::fmt::Display) -> String {
    format!("{failures}\nNo files were changed. Re-read changed guard files and reconcile the patch before submitting fresh revisions.")
}

/// Check exact raw-byte revisions, including files that the patch only reads.
/// A mismatch always precedes publication; this is not CAS against external writers.
pub(crate) async fn validate_revision_guards_interruptible(
    guards: &[FileRevisionGuard],
    bound: &HashMap<PathUri, PathUri>,
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), ApplyPatchError> {
    let mut failures = ConflictReport::default();
    for guard in guards {
        check_patch_cancelled(is_cancelled)?;
        let path = cwd.join(&guard.path.to_string_lossy())?;
        let endpoint = bound.get(&path);
        if endpoint.is_some() {
            endpoints::checked_continuity_identity(fs, &path, endpoint).await?;
        }
        let mut current_excerpt = String::new();
        let current = if guard.expected_sha256.is_some() {
            let read = match endpoint {
                Some(endpoint) => Ok(endpoints::bound_bytes(fs, &path, endpoint).await?),
                None => fs.read_file(&path).await,
            };
            match read {
                Ok(bytes) => {
                    let hash = hex::encode(Sha256::digest(&bytes));
                    if guard.expected_sha256.as_ref().is_some_and(|expected| !expected.matches(&hash))
                        && let Ok(text) = std::str::from_utf8(&bytes) {
                        current_excerpt = bounded_expected_lines(text.lines());
                    }
                    Some(hash)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(source) => return Err(ApplyPatchError::IoError(IoError {
                    context: format!(
                        "Failed to read revision guard {}",
                        path.inferred_native_path_string()
                    ),
                    source,
                })),
            }
        } else {
            match fs.get_metadata(&path).await {
                Ok(_) => Some("present".to_string()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) if endpoint.is_some() && endpoints::is_path_conflict(&error) => {
                    return Err(endpoints::stale_endpoint(&path));
                }
                Err(source) => return Err(ApplyPatchError::IoError(IoError {
                    context: format!(
                        "Failed to inspect revision guard {}",
                        path.inferred_native_path_string()
                    ),
                    source,
                })),
            }
        };
        // `current` is the full hash (or "present"); a supplied prefix is only
        // resolved against it here, never treated as the revision identity.
        if !revision_matches(guard, current.as_deref()) {
            failures.push(&format!(
                "Revision guard failed for {}: expected {}, current {}{}",
                path.inferred_native_path_string(),
                guard.expected_sha256.as_ref().map_or("absent", SourceHashRef::as_str),
                current.as_deref().unwrap_or("absent"),
                if current_excerpt.is_empty() { String::new() } else {
                    format!("\nCurrent excerpt (bounded, from line 1; expected guard supplies a hash only):\n{current_excerpt}")
                },
            ));
            // A later access error must not turn a proven stale binding into a retry.
            if endpoint.is_some() { break; }
        }
    }
    if !failures.text.is_empty() {
        return Err(ApplyPatchError::RevisionGuardMismatch(reread_guard_files(failures.finish())));
    }
    Ok(())
}
