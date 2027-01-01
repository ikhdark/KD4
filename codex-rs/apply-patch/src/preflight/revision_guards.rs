//! Owns the check that guarded files still have their expected revision.

use std::collections::HashMap;
use std::io;

use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use serde::Serialize;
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

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum GuardObservation {
    Absent,
    // A failed absence check observes existence, not the file's contents.
    Present { sha256: Option<String> },
}

impl GuardObservation {
    fn matches(&self, guard: &FileRevisionGuard) -> bool {
        match (self, &guard.expected_sha256) {
            (Self::Absent, None) => true,
            (Self::Present { sha256: Some(hash) }, Some(expected)) => expected.matches(hash),
            _ => false,
        }
    }

    fn description(&self) -> &str {
        match self {
            Self::Absent => "absent",
            Self::Present { sha256 } => sha256.as_deref().unwrap_or("present"),
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
struct GuardConflict {
    submitted_path: String,
    canonical_path: String,
    expected_source_sha256: Option<String>,
    observed: GuardObservation,
    prepared_preimage: bool,
}

/// Evidence from one guard pass. Keep it independent of both the truncated
/// human report and the hunk manifest (dependencies need not have a hunk).
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct RevisionGuardConflicts {
    conflicts: Vec<GuardConflict>,
    omitted: usize,
    #[serde(skip)]
    bytes: usize,
}

impl RevisionGuardConflicts {
    fn record(&mut self, guard: &FileRevisionGuard, path: &PathUri, observed: GuardObservation, prepared_preimage: bool) {
        const MAX_BYTES: usize = 24 * 1024;
        let conflict = GuardConflict {
            submitted_path: guard.path.to_string_lossy().into_owned(),
            canonical_path: path.to_string(),
            expected_source_sha256: guard.expected_sha256.as_ref().map(ToString::to_string),
            observed,
            prepared_preimage,
        };
        if self.omitted == 0 && let Ok(encoded) = serde_json::to_vec(&conflict)
            && self.bytes + encoded.len() + 1 <= MAX_BYTES
        {
            self.bytes += encoded.len() + 1;
            self.conflicts.push(conflict);
        } else {
            self.omitted += 1;
        }
    }

    fn reject(self, report: String) -> ApplyPatchError {
        ApplyPatchError::PreflightRejected {
            error: Box::new(ApplyPatchError::RevisionGuardMismatch(report)),
            rejected: Vec::new(),
            guard_conflicts: Some(self),
        }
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
        let observed = before.map_or(GuardObservation::Absent, |text| GuardObservation::Present {
            sha256: Some(hex::encode(Sha256::digest(text.as_bytes()))),
        });
        if !observed.matches(guard) {
            let report = prepared_preimage_guard_failed(
                path.inferred_native_path_string(),
                guard.expected_sha256.as_ref().map_or("absent", SourceHashRef::as_str),
                observed.description(),
            );
            let mut conflicts = RevisionGuardConflicts::default();
            conflicts.record(guard, &path, observed, true);
            return Err(conflicts.reject(report));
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
    let mut conflicts = RevisionGuardConflicts::default();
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
                    GuardObservation::Present { sha256: Some(hash) }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => GuardObservation::Absent,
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
                Ok(_) => GuardObservation::Present { sha256: None },
                Err(error) if error.kind() == io::ErrorKind::NotFound => GuardObservation::Absent,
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
        // Resolve prefixes only against the full live digest; they never
        // stand in for an observed revision.
        if !current.matches(guard) {
            failures.push(&format!(
                "Revision guard failed for {}: expected {}, current {}{}",
                path.inferred_native_path_string(),
                guard.expected_sha256.as_ref().map_or("absent", SourceHashRef::as_str),
                current.description(),
                if current_excerpt.is_empty() { String::new() } else {
                    format!("\nCurrent excerpt (bounded, from line 1; expected guard supplies a hash only):\n{current_excerpt}")
                },
            ));
            conflicts.record(guard, &path, current, false);
            // A later access error must not turn a proven stale binding into a retry.
            if endpoint.is_some() { break; }
        }
    }
    if !failures.text.is_empty() {
        return Err(conflicts.reject(reread_guard_files(failures.finish())));
    }
    Ok(())
}
