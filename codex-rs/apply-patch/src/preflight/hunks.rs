//! Prepare hunk candidates in order and collect independent failures against the same snapshots.
use std::io;
use std::sync::Arc;

use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;

use super::PreflightConflicts;
use super::finish_preflight;
use super::reconcile::Reconciled;
use super::reconcile::earlier_revision;
use super::reconcile::reconcile;
use super::rust_format;
use super::text_worker::estimated_chunk_work;
use super::text_worker::run_patch_text_work;
use super::update_roots;
use crate::AppliedPatch;
use crate::ApplyPatchError;
use crate::Hunk;
use crate::IoError;
use crate::PatchByteIdentity;
use crate::PatchContextMismatchKind;
use crate::PreflightEndpointFailure;
use crate::ReadRevision;
use crate::check_patch_cancelled;
use crate::counted_replace;
use crate::edit::PreparedSource;
use crate::edit::check_independent_chunk;
use crate::edit::new_contents_from_prepared;
use crate::json_edit;

/// Prepare every update and report every independently invalid chunk in one
/// response. A successful result is reusable only against these exact bytes.
#[allow(
    clippy::too_many_arguments,
    reason = "Preflight carries endpoint and guard conflicts alongside the verified snapshot"
)]
pub(crate) async fn preflight_hunks_interruptible(
    hunks: &[Hunk],
    previous_updates: &[Option<usize>],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    verified: Option<&[Option<AppliedPatch>]>,
    mut failures: PreflightConflicts,
    bound: &std::collections::HashMap<PathUri, PathUri>,
    revisions: ReadRevision,
) -> Result<Vec<Option<AppliedPatch>>, ApplyPatchError> {
    let mut prepared = Vec::with_capacity(hunks.len());
    let final_updates = final_update_roots(hunks, previous_updates);
    for (ordinal, hunk) in hunks.iter().enumerate() {
        check_patch_cancelled(is_cancelled)?;
        if failures.blocked_sources.contains(&ordinal) {
            prepared.push(None);
            continue;
        }
        let path = hunk.resolve_path(cwd)?;
        let endpoint = bound.get(&path);
        match hunk {
            Hunk::UpdateFile { chunks, .. } => {
                let hunk_ordinal = Some(ordinal + 1);
                let previous_update = previous_updates.get(ordinal).copied().flatten();
                let original_contents = match previous_update {
                    // A repeated update edits its predecessor's result. When the
                    // predecessor failed, that failure is reported and no source
                    // remains to check this hunk against.
                    Some(previous) => match prepared.get(previous) {
                        Some(Some(AppliedPatch { new_contents, .. })) => {
                            Arc::clone(new_contents)
                        }
                        _ => {
                            prepared.push(None);
                            continue;
                        }
                    },
                    // A read failure applies to every chunk alike; report it once.
                    None => match super::endpoints::read_text(fs, &path, endpoint).await {
                        Ok(contents) => Arc::from(contents),
                        Err(error) => {
                            failures.rejected.push(rejected_read(ordinal, &error));
                            failures.push(error, false);
                            prepared.push(None);
                            continue;
                        }
                    },
                };
                let hunk_path = hunk.path().to_path_buf();
                let first = final_updates[ordinal];
                // A bound endpoint restores one exact object, which a merge would not be.
                let earlier = if previous_update.is_none() && endpoint.is_none() {
                    earlier_revision(hunk, &path, &original_contents, revisions)
                } else {
                    None
                };
                let extra_source_bytes =
                    prior_source(first, ordinal, &prepared).map_or(0, str::len)
                        + earlier.as_ref().map_or(0, |text| text.len());
                // Only same-request candidates derived from byte-identical sources
                // (including in-memory chain predecessors) can skip matching.
                let reused = verified.and_then(|items| items.get(ordinal)?.as_ref())
                    .filter(|candidate| candidate.original_contents == original_contents)
                    .map(|candidate| (candidate.new_contents.clone(), candidate.merged_with.clone()));
                let rejected_source;
                (prepared, failures, rejected_source) = run_patch_text_work(
                    &path,
                    original_contents,
                    chunks,
                    extra_source_bytes,
                    is_cancelled,
                    move |path, original_contents, chunks, worker_cancel| {
                        let mut rejected_source = None;
                        let source = PreparedSource::with_cancel(&original_contents, worker_cancel);
                        let mut candidate = reused.map_or_else(
                            || new_contents_from_prepared(path, &source, chunks, hunk_ordinal)
                                .map(|text| (Arc::from(text), None)),
                            Ok,
                        );
                        if let Some(earlier) = earlier
                            && candidate.as_ref().is_err_and(ApplyPatchError::is_revision_guard_mismatch)
                        {
                            match reconcile(path, &earlier, &original_contents, chunks, worker_cancel)? {
                                Some(Reconciled::Merged { text, later_change }) =>
                                    candidate = Ok((Arc::from(text), Some(later_change))),
                                // One answer for the file. Each chunk names the same stale revision.
                                Some(Reconciled::Conflict(error)) => {
                                    rejected_source = Some(observed_preimage(ordinal, None, &original_contents));
                                    failures.push(error, false);
                                    prepared.push(None);
                                    return Ok((prepared, failures, rejected_source));
                                }
                                None => {}
                            }
                        }
                        match candidate {
                            Ok((new_contents, merged_with)) => {
                                let update = AppliedPatch {
                                    original_contents,
                                    new_contents,
                                    merged_with,
                                };
                                // Validate only the final result of a chain, before any write.
                                if let Some(error) = update_regression(
                                    &hunk_path,
                                    ordinal,
                                    first,
                                    &prepared,
                                    &update,
                                    worker_cancel,
                                ) {
                                    rejected_source = Some(observed_preimage(ordinal, previous_update, &update.original_contents));
                                    failures.push(error, false);
                                    prepared.push(None);
                                } else {
                                    prepared.push(Some(update));
                                }
                            }
                            Err(mut error) => {
                                if !matches!(error, ApplyPatchError::PatchContextMismatch(_)) {
                                    rejected_source = Some(observed_preimage(ordinal, previous_update, &original_contents));
                                }
                                mark_chained_mismatch(&mut error, previous_update);
                                // Keep the ordered matching error, then enumerate later
                                // independently broken chunks against this same snapshot.
                                // Chunks through the failing one either matched in order
                                // or are that failure, so alone they add nothing new.
                                let failed_chunks = match &error {
                                    ApplyPatchError::PatchContextMismatch(mismatch) => {
                                        mismatch.chunk_ordinal
                                    }
                                    _ => 0,
                                };
                                failures.push(error, false);
                                const MAX_EXTRA_MATCH_WORK: usize = 32 * 1024 * 1024;
                                let mut remaining = MAX_EXTRA_MATCH_WORK.max(
                                    original_contents.len().saturating_mul(4)
                                );
                                for (index, chunk) in chunks.iter().enumerate().skip(failed_chunks) {
                                    check_patch_cancelled(worker_cancel)?;
                                    let work = source.counted_work.borrow();
                                    if work.already_reported_guard(chunk) {
                                        continue;
                                    }
                                    let cost = estimated_chunk_work(original_contents.len(), chunk);
                                    if work.exhausted() || cost > remaining {
                                        failures.push(ApplyPatchError::ComputeReplacements(format!(
                                            "Hunk {}: {} independent chunk checks not performed after the diagnostic work limit.",
                                            ordinal + 1, chunks.len() - index
                                        )), false);
                                        break;
                                    }
                                    drop(work);
                                    remaining -= cost;
                                    if let Err(mut error) = check_independent_chunk(
                                        path,
                                        &source,
                                        std::slice::from_ref(chunk),
                                        hunk_ordinal,
                                    ) {
                                        if let ApplyPatchError::PatchContextMismatch(ref mut mismatch) =
                                            error
                                        {
                                            // Alone, a later chunk loses the anchor its
                                            // predecessors give it in sequence, so an
                                            // ambiguity found here is not independent.
                                            if index > 0
                                                && mismatch.kind == PatchContextMismatchKind::AmbiguousMatch
                                            {
                                                continue;
                                            }
                                            mismatch.chunk_ordinal = index + 1;
                                        }
                                        mark_chained_mismatch(&mut error, previous_update);
                                        failures.push(error, true);
                                    }
                                }
                                // Do not label an in-memory predecessor as an observed file.
                                // Spend only remaining diagnostic work after all normal checks.
                                if previous_update.is_none() && let Some(hash) = source.hash.get() {
                                    counted_replace::stale_sites(
                                        &original_contents,
                                        hash,
                                        ordinal + 1,
                                        chunks,
                                        &mut source.counted_work.borrow_mut(),
                                        &mut failures.stale_locations,
                                    )?;
                                }
                                prepared.push(None);
                            }
                        }
                        Ok((prepared, failures, rejected_source))
                    },
                )
                .await?;
                failures.rejected.extend(rejected_source);
            }
            Hunk::DeleteFile { .. } => match super::endpoints::read_text(fs, &path, endpoint).await {
                Ok(contents) => prepared.push(Some(AppliedPatch {
                    original_contents: Arc::from(contents),
                    new_contents: Arc::from(""),
                    merged_with: None,
                })),
                Err(error) => {
                    failures.rejected.push(rejected_read(ordinal, &error));
                    failures.push(error, false);
                    prepared.push(None);
                }
            },
            Hunk::AddFile { contents, .. } => {
                match fs.get_metadata(&path).await {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        // Add contents are immutable between verification and publication.
                        if verified.is_none() && rust_format::rust_path(hunk.path()) && rust_format::candidate(contents) {
                            let target = hunk.path().to_path_buf();
                            let error = run_patch_text_work(
                                &path, Arc::from(contents.as_str()), &[], 0, is_cancelled,
                                move |_, after, _, cancel| Ok(rust_format::regression(&target, "", &after, cancel)),
                            ).await?;
                            if let Some(error) = error {
                                failures.rejected.push(PreflightEndpointFailure {
                                    hunk_index: ordinal, destination: false, observed: Some(PatchByteIdentity::Absent),
                                });
                                failures.push(error, false);
                            }
                        }
                    }
                    Ok(_) => {
                        failures.rejected.push(PreflightEndpointFailure { hunk_index: ordinal, destination: false, observed: None });
                        let present = fs.read_file(&path).await.ok();
                        let message = format!(
                            "{}{} No files were changed.",
                            occupied_addition(&path), present_content(hunk.path(), contents, present.as_deref()),
                        );
                        let error = if endpoint.is_some() {
                            ApplyPatchError::RevisionGuardMismatch(message)
                        } else {
                            ApplyPatchError::ComputeReplacements(message)
                        };
                        failures.push(error, false);
                    }
                    Err(source) => {
                        failures.rejected.push(PreflightEndpointFailure { hunk_index: ordinal, destination: false, observed: None });
                        let error = if endpoint.is_some() && super::endpoints::is_path_conflict(&source) {
                            super::endpoints::stale_endpoint(&path)
                        } else {
                            ApplyPatchError::IoError(IoError {
                                context: format!("Failed to inspect addition {}", path.inferred_native_path_string()),
                                source,
                            })
                        };
                        failures.push(error, false);
                    }
                }
                prepared.push(None);
            }
        }
    }
    finish_preflight(failures)?;
    Ok(prepared)
}

fn rejected_read(hunk_index: usize, error: &ApplyPatchError) -> PreflightEndpointFailure {
    let observed = match error {
        ApplyPatchError::IoError(error) if error.source.kind() == io::ErrorKind::NotFound => {
            Some(PatchByteIdentity::Absent)
        }
        _ => None,
    };
    PreflightEndpointFailure { hunk_index, destination: false, observed }
}

fn observed_preimage(hunk_index: usize, previous: Option<usize>, contents: &str) -> PreflightEndpointFailure {
    // A predecessor's in-memory bytes are not an observation of the physical endpoint.
    let observed = previous.is_none().then(|| PatchByteIdentity::Present {
        sha256: hex::encode(Sha256::digest(contents.as_bytes())),
        bytes: Some(contents.len()),
    });
    PreflightEndpointFailure { hunk_index, destination: false, observed }
}

fn checks_regressions(path: &std::path::Path) -> bool {
    rust_format::rust_path(path)
        || path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn final_update_roots(hunks: &[Hunk], previous_updates: &[Option<usize>]) -> Vec<Option<usize>> {
    let roots = update_roots(previous_updates);
    let mut final_updates = vec![None; hunks.len()];
    for (index, hunk) in hunks.iter().enumerate() {
        if checks_regressions(hunk.path()) {
            final_updates[index] = Some(roots[index]);
        }
    }
    for previous in previous_updates.iter().flatten() {
        final_updates[*previous] = None;
    }
    final_updates
}

/// Add File never overwrites. Preflight and publication each end the sentence
/// with what matters at that point.
pub(crate) fn occupied_addition(path: &codex_utils_path_uri::PathUri) -> String {
    format!(
        "Add File is create-only; {} already exists. Use Update File with a current codex-range source hash",
        path.inferred_native_path_string(),
    )
}

/// What an occupied addition needs next: nothing, or the header that replaces the file.
fn present_content(path: &std::path::Path, wanted: &str, present: Option<&[u8]>) -> String {
    use sha2::Digest;
    match present {
        Some(present) if present == wanted.as_bytes() => {
            ". It already has exactly this content: leave this file out of the patch.".into()
        }
        Some(present) => format!(
            " {}. `*** Update File: {}` changes it.",
            hex::encode(sha2::Sha256::digest(present)), path.display(),
        ),
        None => ".".into(),
    }
}

fn edits_result_of_hunk_note(previous_hunk: usize) -> String {
    format!("\nThis hunk edits the result of hunk {previous_hunk} for the same file; the current lines and hash describe that result.")
}

/// Labels a mismatch in a hunk that edits an earlier hunk's result, which
/// exists only in memory, so its lines and hash are not read as the file's.
fn mark_chained_mismatch(error: &mut ApplyPatchError, previous_update: Option<usize>) {
    if let (Some(previous), ApplyPatchError::PatchContextMismatch(mismatch)) =
        (previous_update, error)
    {
        mismatch.edits_result_of_hunk = Some(previous + 1);
        mismatch.message.push_str(&edits_result_of_hunk_note(previous + 1));
    }
}

fn prior_source(
    first: Option<usize>,
    index: usize,
    prepared: &[Option<AppliedPatch>],
) -> Option<&str> {
    let first = first.filter(|first| *first != index)?;
    Some(&prepared.get(first)?.as_ref()?.original_contents)
}

/// Compare the initial source with the final candidate, never intermediate hunks.
fn update_regression(
    path: &std::path::Path,
    index: usize,
    first: Option<usize>,
    prepared: &[Option<AppliedPatch>],
    update: &AppliedPatch,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<ApplyPatchError> {
    let source = if first? == index {
        update.original_contents.as_ref()
    } else {
        prior_source(first, index, prepared)?
    };
    candidate_regression(path, source, &update.new_contents, cancelled)
}

/// A move can replace a valid destination even if the source was malformed.
/// Use the same checks and cancellable worker as for the source, moving the
/// destination string through the job rather than copying a second snapshot.
pub(super) async fn validate_move_destination(
    hunk: &Hunk,
    index: usize,
    path: &PathUri,
    before: String,
    update: &AppliedPatch,
    cancelled: &(dyn Fn() -> bool + Sync),
    failures: &mut PreflightConflicts,
) -> Result<String, ApplyPatchError> {
    if !checks_regressions(hunk.path()) {
        return Ok(before);
    }
    let target = hunk.path().to_path_buf();
    let (before, rejection) = run_patch_text_work(
        path, Arc::clone(&update.new_contents), &[], before.len(), cancelled,
        move |_, after, _, cancel| {
            let rejection = candidate_regression(&target, &before, &after, cancel).map(|error| {
                let mut endpoint = observed_preimage(index, None, &before);
                endpoint.destination = true;
                (error, endpoint)
            });
            Ok((before, rejection))
        },
    ).await?;
    if let Some((error, endpoint)) = rejection {
        failures.rejected.push(endpoint);
        failures.push(error, false);
    }
    Ok(before)
}

fn candidate_json_invalid(path: impl std::fmt::Display, error: impl std::fmt::Display) -> String {
    format!("{path} was valid JSON before this patch; candidate is invalid: {error}. No files were changed.")
}

fn candidate_regression(
    path: &std::path::Path,
    source: &str,
    candidate: &str,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<ApplyPatchError> {
    if source == candidate {
        return None;
    }
    if rust_format::rust_path(path) {
        return rust_format::regression(path, source, candidate, cancelled);
    }
    invalid_json_candidate(path, source, candidate).map(|error| {
        ApplyPatchError::ComputeReplacements(candidate_json_invalid(path.display(), json_edit::bounded_json_error(&error)))
    })
}

fn invalid_json_candidate(
    path: &std::path::Path,
    original_contents: &str,
    new_contents: &str,
) -> Option<serde_json::Error> {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
        && serde_json::from_str::<serde::de::IgnoredAny>(original_contents).is_ok()
    {
        serde_json::from_str::<serde::de::IgnoredAny>(new_contents).err()
    } else {
        None
    }
}
