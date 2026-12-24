//! Prepare verified actions and recheck the same preconditions before publication.
pub(super) mod endpoints;
mod hunks;
mod rust_format;
mod text_worker;

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::hash::BuildHasher;
use std::io;

use anyhow::Context;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;

use crate::AppliedPatch;
use crate::ApplyPatchAction;
use crate::ApplyPatchArgs;
use crate::ApplyPatchError;
use crate::ApplyPatchFileChange;
use crate::ApplyPatchFileUpdate;
use crate::FileRevisionGuard;
use crate::Hunk;
use crate::IoError;
use crate::PreflightEndpointFailure;
use crate::SourceHashRef;
use crate::UpdateFileChunk;
use crate::check_patch_cancelled;
use crate::counted_replace;
use crate::edit::PreparedSource;
use crate::edit::mismatch::bounded_expected_lines;
use crate::json_edit;
use crate::seek_sequence;
use crate::unique_anchor;
use endpoints::MutationEndpoints;
use endpoints::resolve_mutation_endpoints;
pub(super) use hunks::preflight_hunks_interruptible;

/// Verify a parsed patch against the selected filesystem and prepare its changes.
pub async fn verify_apply_patch_args(
    args: ApplyPatchArgs,
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<ApplyPatchAction, ApplyPatchError> {
    let ApplyPatchArgs {
        patch,
        hunks,
        revision_guards,
        ..
    } = args;
    let (endpoints, mut conflicts) =
        resolve_mutation_endpoints(&hunks, &revision_guards, cwd, fs, sandbox, &|| false).await?;
    let MutationEndpoints { previous_updates, bound, .. } = &endpoints;
    let validation = validate_revision_guards_interruptible(
        &revision_guards, bound, cwd, fs, sandbox, &|| false,
    ).await;
    if bound.is_empty() {
        conflicts.record_guards(validation)?;
    } else {
        validation?;
    }
    // Preflight checks independent sources even if another endpoint collided.
    // A rejected plan can never yield a prepared action.
    let prepared = preflight_hunks_interruptible(
        &hunks, previous_updates, cwd, fs, sandbox, &|| false, None, conflicts,
        bound,
    ).await?;
    let destination_preimages =
        capture_destination_preimages_interruptible(&hunks, bound, cwd, fs, sandbox, &|| false, Some(&prepared)).await?;
    validate_prepared_guards(
        &revision_guards, &endpoints, cwd, &hunks, &prepared, &destination_preimages, &|| false,
    )?;
    validate_revision_guards_interruptible(&revision_guards, bound, cwd, fs, sandbox, &|| false).await?;

    let mut changes = HashMap::new();
    let mut updates = HashMap::new();
    // Repeated updates of one file propose one change under the first hunk's
    // path, from the source it read to the last hunk's result.
    let roots = update_roots(previous_updates);
    let mut has_successor = vec![false; previous_updates.len()];
    for &previous in previous_updates.iter().flatten() {
        has_successor[previous] = true;
    }
    for (index, (hunk, candidate)) in hunks.iter().zip(&prepared).enumerate() {
        let mut path = hunk.resolve_path(cwd)?;
        let change = match (hunk, candidate) {
            (Hunk::AddFile { contents, .. }, _) => ApplyPatchFileChange::Add { content: contents.clone() },
            (Hunk::DeleteFile { .. }, Some(prepared)) => ApplyPatchFileChange::Delete {
                content: prepared.original_contents.to_string(),
            },
            (Hunk::UpdateFile { .. }, Some(candidate)) => {
                if has_successor[index] {
                    continue;
                }
                let first = roots[index];
                let source = if first == index {
                    candidate
                } else {
                    path = hunks[first].resolve_path(cwd)?;
                    prepared[first].as_ref().ok_or_else(|| {
                        ApplyPatchError::ComputeReplacements(format!(
                            "patch preflight did not prepare {}",
                            path.inferred_native_path_string()
                        ))
                    })?
                };
                // Select the initial and final snapshots directly: the last
                // hunk's intermediate preimage is not part of the preview.
                let preview = AppliedPatch {
                    original_contents: source.original_contents.clone(),
                    new_contents: candidate.new_contents.clone(),
                };
                updates.insert(path, (preview, hunk.resolve_move_path(cwd)?));
                continue;
            }
            (Hunk::DeleteFile { .. } | Hunk::UpdateFile { .. }, None) => {
                return Err(ApplyPatchError::ComputeReplacements(format!(
                    "patch preflight did not prepare {}",
                    path.inferred_native_path_string()
                )));
            }
        };
        changes.insert(path, change);
    }
    for (path, (prepared, move_path)) in updates {
        let ApplyPatchFileUpdate {
            unified_diff,
            content: new_content,
            ..
        } = prepared.into_file_update().await?;
        changes.insert(
            path,
            ApplyPatchFileChange::Update {
                unified_diff,
                move_path,
                new_content,
            },
        );
    }
    endpoints.revalidate(fs, sandbox, &|| false).await?;
    Ok(ApplyPatchAction {
        changes,
        endpoints,
        destination_preimages,
        prepared,
        prepared_hunks: hunks,
        prepared_guards: revision_guards,
        prepared_request_sha256: crate::prepared_request_sha256(&patch, cwd),
        patch,
        cwd: cwd.clone(),
    })
}

#[derive(Default)]
struct ConflictReport {
    text: String,
    omitted: usize,
}

pub(super) const MAX_CONFLICT_BYTES: usize = 32 * 1024;

impl ConflictReport {
    fn push(&mut self, message: &str) {
        // Leave space for the omitted count, even after a full first entry.
        const MAX_BYTES: usize = MAX_CONFLICT_BYTES - 64;
        const TRUNCATED: &str = "\n[conflict truncated; read the target for exact source]";
        if self.omitted > 0 {
            self.omitted += 1;
        } else if self.text.is_empty() && message.len() > MAX_BYTES {
            self.text.push_str(&message[..message.floor_char_boundary(MAX_BYTES - TRUNCATED.len())]);
            self.text.push_str(TRUNCATED);
        } else if message.len() > MAX_BYTES.saturating_sub(self.text.len() + 2) {
            self.omitted += 1;
        } else {
            if !self.text.is_empty() {
                self.text.push_str("\n\n");
            }
            self.text.push_str(message);
        }
    }

    fn finish(mut self) -> String {
        if self.omitted > 0 {
            let _ = write!(self.text, "\n[{} additional conflicts omitted]", self.omitted);
        }
        self.text
    }
}

#[derive(Default)]
pub(crate) struct PreflightConflicts {
    rejected: Vec<PreflightEndpointFailure>,
    blocked_sources: HashSet<usize>,
    errors: Vec<ApplyPatchError>,
    // Index the first occurrence, not a second copy of every rendered message.
    first_by_fingerprint: HashMap<u64, usize>,
    report: ConflictReport,
    stale_locations: counted_replace::StaleLocations,
}

impl PreflightConflicts {
    fn record_guards(&mut self, result: Result<(), ApplyPatchError>) -> Result<(), ApplyPatchError> {
        match result {
            Err(error @ ApplyPatchError::RevisionGuardMismatch(_)) => {
                self.push(error, false);
                Ok(())
            }
            other => other,
        }
    }

    fn push(&mut self, error: ApplyPatchError, independent: bool) {
        let message = error.to_string();
        let fingerprint = self.first_by_fingerprint.hasher().hash_one(&message);
        if let Some(&first) = self.first_by_fingerprint.get(&fingerprint) {
            // Fingerprints only select where to check; a collision must not
            // suppress distinct recovery evidence. Equal messages have the
            // same fingerprint and cannot occur before this index.
            if independent
                && self.errors[first..]
                    .iter()
                    .any(|prior| prior.to_string() == message)
            {
                return;
            }
        } else {
            self.first_by_fingerprint.insert(fingerprint, self.errors.len());
        }
        self.report.push(&message);
        self.errors.push(error);
    }
}

fn revision_matches(guard: &FileRevisionGuard, current: Option<&str>) -> bool {
    match (&guard.expected_sha256, current) {
        (Some(expected), Some(hash)) => expected.matches(hash),
        (None, None) => true,
        _ => false,
    }
}

/// Live checks before and after preparation can both see A while the actual
/// preimage is B. Bind guards to that snapshot too, including aliased spellings.
/// Only the root of an update chain observes the physical file.
pub(super) fn validate_prepared_guards(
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
            return Err(ApplyPatchError::RevisionGuardMismatch(format!(
                "Revision guard failed for {}: expected {}, prepared preimage {}. No files were changed.",
                path.inferred_native_path_string(),
                guard.expected_sha256.as_ref().map_or("absent", SourceHashRef::as_str),
                hash.as_deref().unwrap_or("absent"),
            )));
        }
    }
    Ok(())
}

/// Check exact raw-byte revisions, including files that the patch only reads.
/// A mismatch always precedes publication; this is not CAS against external writers.
pub(super) async fn validate_revision_guards_interruptible(
    guards: &[FileRevisionGuard],
    bound: &HashMap<PathUri, PathUri>,
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), ApplyPatchError> {
    let mut failures = ConflictReport::default();
    for guard in guards {
        check_patch_cancelled(is_cancelled)?;
        let path = cwd.join(&guard.path.to_string_lossy())?;
        let endpoint = bound.get(&path);
        if endpoint.is_some() {
            endpoints::checked_continuity_identity(fs, &path, sandbox, endpoint).await?;
        }
        let mut current_excerpt = String::new();
        let current = if guard.expected_sha256.is_some() {
            let read = match endpoint {
                Some(endpoint) => Ok(endpoints::bound_bytes(fs, &path, endpoint, sandbox).await?),
                None => fs.read_file(&path, sandbox).await,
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
            match fs.get_metadata(&path, sandbox).await {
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
        return Err(ApplyPatchError::RevisionGuardMismatch(format!(
            "{}\nNo files were changed. Re-read changed guard files and reconcile the patch before submitting fresh revisions.",
            failures.finish(),
        )));
    }
    Ok(())
}

pub(super) fn finish_preflight(mut failures: PreflightConflicts) -> Result<(), ApplyPatchError> {
    let rejected = failures.rejected;
    let mut error = match failures.errors.len() {
        0 => return Ok(()),
        1 => match failures.errors.remove(0) {
            ApplyPatchError::ComputeReplacements(message) if message.len() > MAX_CONFLICT_BYTES => {
                ApplyPatchError::ComputeReplacements(failures.report.finish())
            }
            ApplyPatchError::RevisionGuardMismatch(message) if message.len() > MAX_CONFLICT_BYTES => {
                ApplyPatchError::RevisionGuardMismatch(failures.report.finish())
            }
            error => error,
        },
        _ => {
            let report = format!(
                "Patch preflight found {} conflicts; no files were changed.\n{}",
                failures.errors.len(),
                failures.report.finish()
            );
            // Keep the typed mismatches in declaration order. Without them the
            // retry receipt reports no observed source, which costs a re-read
            // round trip that the single-conflict path does not need.
            let revision_guard_mismatch = failures.errors.iter()
                .any(ApplyPatchError::is_revision_guard_mismatch);
            let mismatches = failures.errors.into_iter()
                .filter_map(|failure| match failure {
                    ApplyPatchError::PatchContextMismatch(mismatch) => Some(mismatch),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if mismatches.is_empty() && !revision_guard_mismatch {
                ApplyPatchError::ComputeReplacements(report)
            } else {
                ApplyPatchError::MultiplePatchConflicts {
                    report,
                    mismatches,
                    revision_guard_mismatch,
                }
            }
        }
    };
    match &mut error {
        ApplyPatchError::RevisionGuardMismatch(report)
        | ApplyPatchError::MultiplePatchConflicts { report, revision_guard_mismatch: true, .. } => {
            failures.stale_locations.append_to(report);
        }
        _ => {}
    }
    if rejected.is_empty() {
        Err(error)
    } else {
        Err(ApplyPatchError::PreflightRejected { error: Box::new(error), rejected })
    }
}

/// Capture every publication endpoint before any write, including absence.
pub(super) async fn capture_destination_preimages_interruptible(
    hunks: &[Hunk],
    bound: &HashMap<PathUri, PathUri>,
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    prepared: Option<&[Option<AppliedPatch>]>,
) -> Result<HashMap<PathUri, Option<String>>, ApplyPatchError> {
    let mut destinations = HashMap::new();
    let mut failures = PreflightConflicts::default();
    for (index, hunk) in hunks.iter().enumerate() {
        check_patch_cancelled(is_cancelled)?;
        let Some(path) = hunk.resolve_destination(cwd)? else {
            continue;
        };
        // Bound plans only have create destinations. Presence itself is a
        // conflict; reading the bytes could follow a newly installed link.
        if bound.contains_key(&path) {
            match fs.get_metadata(&path, sandbox).await {
                Ok(_) => return Err(endpoints::stale_endpoint(&path)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    destinations.insert(path, None);
                    continue;
                }
                Err(error) if endpoints::is_path_conflict(&error) => {
                    return Err(endpoints::stale_endpoint(&path));
                }
                Err(source) => return Err(ApplyPatchError::IoError(IoError {
                    context: format!("Failed to inspect patch destination {path}"), source,
                })),
            }
        }
        let content = match fs.read_file_text(&path, sandbox).await {
            Ok(content) => Some(content),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(source) => return Err(ApplyPatchError::IoError(IoError {
                context: format!("Failed to read patch destination {path}"), source,
            })),
        };
        // Validate both the original proposal and a candidate rebuilt
        // under the transaction, using the exact destination snapshot.
        let content = match (content, prepared.and_then(|items| items.get(index))) {
            (Some(before), Some(Some(update))) => Some(hunks::validate_move_destination(
                hunk, index, &path, before, update, is_cancelled, &mut failures,
            ).await?),
            (content, _) => content,
        };
        destinations.insert(path, content);
    }
    finish_preflight(failures)?;
    Ok(destinations)
}

/// Compute each update-chain root once in hunk order.
pub(crate) fn update_roots(previous_updates: &[Option<usize>]) -> Vec<usize> {
    let mut roots = Vec::with_capacity(previous_updates.len());
    for (index, previous) in previous_updates.iter().enumerate() {
        let root = previous.map_or(index, |previous| roots[previous]);
        roots.push(root);
    }
    roots
}

/// A verified update rebuilt against a newer source may land only where each
/// textual chunk still identifies one location. Within one snapshot, tier
/// precedence and the nearest match after an earlier chunk choose correctly;
/// across a concurrent edit they can move the approved change onto another
/// writer's copy of its lines. An unchanged result needs no check.
pub(super) fn ensure_rebased_updates_keep_their_sites(
    hunks: &[Hunk],
    cwd: &PathUri,
    previous_updates: &[Option<usize>],
    prepared: &[Option<AppliedPatch>],
    action: &ApplyPatchAction,
) -> anyhow::Result<()> {
    // Repeated updates of one file were verified as one change under the first
    // hunk's path, ending with the last hunk's result.
    let roots = update_roots(previous_updates);
    let mut last_updates = HashMap::new();
    for (index, hunk) in hunks.iter().enumerate() {
        if matches!(hunk, Hunk::UpdateFile { .. }) {
            last_updates.insert(roots[index], index);
        }
    }
    for (index, hunk) in hunks.iter().enumerate() {
        let Hunk::UpdateFile { chunks, .. } = hunk else {
            continue;
        };
        let first = roots[index];
        let path = hunks[first].resolve_path(cwd)?;
        let verified = match action.changes().get(&path) {
            Some(ApplyPatchFileChange::Update { new_content, .. }) => Some(new_content),
            _ => None,
        };
        let current = last_updates
            .get(&first)
            .and_then(|last| prepared.get(*last)?.as_ref())
            .map(|update| &update.new_contents);
        if verified.is_some() && verified == current {
            continue;
        }
        let source = prepared
            .get(index)
            .and_then(Option::as_ref)
            .context("update was not prepared before writes")?;
        // A competing edit can remove the selected occurrence, leaving
        // only a previously weaker or later match on the new snapshot.
        // Uniqueness on just that snapshot cannot prove continuity.
        let approved = action.prepared.get(index).and_then(Option::as_ref)
            .context("verified update is missing its prepared source")?;
        if let Some(chunk) = chunk_without_unique_site(&source.original_contents, chunks)
            .or_else(|| chunk_without_unique_site(&approved.original_contents, chunks))
        {
            anyhow::bail!(
                "{} changed after verification, and chunk {chunk} of hunk {} does not identify exactly one location on both revisions; no files were changed. Re-read the current source and regenerate the patch.",
                path.inferred_native_path_string(),
                index + 1
            );
        }
    }
    Ok(())
}

/// The 1-based ordinal of the first textual chunk whose site, its `@@` anchor
/// line followed by its old lines, `source` does not contain exactly once at
/// any match tier. Revision-bound edits are checked by their whole-file hash.
fn chunk_without_unique_site(source: &str, chunks: &[UpdateFileChunk]) -> Option<usize> {
    let source = PreparedSource::new(source);
    let (lines, _) = source.line_view(chunks);
    chunks
        .iter()
        .position(|chunk| {
            let context = chunk.change_context.as_ref();
            if json_edit::is_json_chunk(chunk)
                || unique_anchor::is_anchor_chunk(chunk)
                || context.is_some_and(|context| context.starts_with("codex-range ")
                || context.starts_with(counted_replace::PREFIX)) {
                return false;
            }
            let site = context
                .into_iter()
                .chain(&chunk.old_lines)
                .cloned()
                .collect::<Vec<_>>();
            !site.is_empty()
                && seek_sequence::candidate_starts_at_any_tier(&lines, &site, 2).len() != 1
        })
        .map(|index| index + 1)
}
