//! Owns the match between declared source changes and the observed dispatch-to-handoff delta.

use std::collections::BTreeSet;

use crate::scope::normalize_repo_path_async;
use super::host_recorded;
use super::patch_ledger::PatchLedger;
use super::super::*;

const READ_ONLY_DECLARES_NO_CHANGES: &str = "read-only assignments cannot declare source changes";

pub(super) async fn validate_declared_changes_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    draft: &mut ReceiptDraft,
) -> StoreResult<Option<crate::SourceManifest>> {
    let canonical_root = sqlx::query_scalar::<_, String>(
        "SELECT canonical_root FROM assignment_repositories WHERE assignment_id = ?",
    ).bind(assignment.assignment_id.to_string()).fetch_optional(&mut **transaction).await?
        .ok_or(StoreError::RepositoryBindingMissing(assignment.assignment_id))?;
    let mut declared = BTreeSet::new();
    for change in &mut draft.declared_changes {
        crate::model::validate_nonempty("declared change summary", &change.summary)?;
        change.path = normalize_repo_path_async(Path::new(&canonical_root), &change.path).await?;
        // Only the assignment's private scratch files lie outside its manifest.
        if !crate::scope::is_worker_scratch(assignment, &change.path) && !declared.insert(change.path.clone()) {
            return Err(StoreError::InvalidAssignment(format!("duplicate declared change {}", change.path)));
        }
    }
    if assignment.write_scope.is_empty() {
        if !draft.declared_changes.is_empty() {
            return Err(StoreError::InvalidAssignment(READ_ONLY_DECLARES_NO_CHANGES.into()));
        }
        return Ok(None);
    }
    let before = crate::dispatch_manifest(assignment, attempt.amendment.as_ref())?;
    let after = crate::write_contract::capture_assignment_write_manifest(
        PathBuf::from(canonical_root.as_str()), assignment,
    ).await?;
    let ledger = PatchLedger::for_receipt_tx(
        transaction, assignment, attempt.attempt_id, &mut draft.risks,
    ).await?;
    validate_completion_manifest_delta(
        Path::new(&canonical_root), assignment, attempt, &before, &after, &declared, draft, ledger,
    )?;
    Ok(Some(after))
}

fn declared_changes_must_match_delta(expected: &[&str], declared: impl std::fmt::Debug) -> String {
    format!("the host's record of this attempt's writes is incomplete, so declared_changes must match the observed scoped dispatch-to-handoff delta; expected {expected:?}, declared {declared:?}; this comparison does not attribute edits to a worker")
}

fn declared_changes_unobserved(unchanged: impl std::fmt::Debug, observed: impl std::fmt::Debug) -> String {
    format!("declared changes name paths with no observed change since dispatch: {unchanged:?}; observed scoped changes are {observed:?}")
}

/// An assigned scratch folder can hold files that the host does not hash.
fn why_not_observed<'a>(
    paths: impl IntoIterator<Item = &'a String>, before: &crate::SourceManifest, after: &crate::SourceManifest,
) -> String {
    let reasons = paths.into_iter().filter_map(|path| after.why_unhashed(path).or_else(|| before.why_unhashed(path)));
    reasons.map(|reason| format!(". {reason}")).collect()
}

// The ledger holds only what this attempt wrote through apply_patch. A file that its own
// commands wrote looks the same here as one from somebody else.
fn declared_changes_not_patched(unattributed: impl std::fmt::Debug) -> String {
    format!("declared changes name paths that were not written through this attempt's patches, so the host cannot tell who wrote them: {unattributed:?}. Leave them out of declared_changes; the receipt lists them as a risk")
}

fn unattributed_changes_note(paths: impl std::fmt::Display) -> String {
    format!("Scoped paths changed since dispatch, but not through this attempt's patches. A command of this attempt or another writer can have written them, so their author is unknown: {paths}")
}

fn changed_after_patch(path: &str) -> String {
    format!("This attempt patched {path}, but the file changed again after its last patch: by a command of this attempt or by another writer. Check the net change before attributing it.")
}

fn large_after_patch(path: &str) -> String {
    format!("This attempt patched {path}, which is now too large to hash. Whether it changed again after the patch was not compared.")
}

fn build_folders_not_compared(folders: impl std::fmt::Display) -> String {
    format!("Nothing in these folders of build output or Git-ignored files was compared, so changes there are not listed, also to files that were patched or present at dispatch: {folders}")
}

/// The first paths, and how many more there are.
fn listed(paths: &[&str]) -> String {
    const LISTED: usize = 12;
    let mut text = paths.iter().take(LISTED).copied().collect::<Vec<_>>().join(", ");
    if paths.len() > LISTED {
        text.push_str(&format!(", and {} more", paths.len() - LISTED));
    }
    text
}

fn validate_completion_manifest_delta(
    root: &Path,
    assignment: &Assignment,
    attempt: &Attempt,
    before: &crate::SourceManifest,
    after: &crate::SourceManifest,
    declared: &BTreeSet<String>,
    draft: &mut ReceiptDraft,
    ledger: PatchLedger,
) -> StoreResult<()> {
    let mut authorizer = crate::write_contract::SourceWriteAuthorizer::new(root, assignment, attempt.amendment.as_ref())?;
    let changed = before.changes_to(after);
    let unread_folders = before.unread_folders().chain(after.unread_folders()).collect::<BTreeSet<_>>();
    if !unread_folders.is_empty() {
        draft.risks.push(build_folders_not_compared(listed(&unread_folders.into_iter().collect::<Vec<_>>())));
    }

    let paths = changed.iter().map(|(path, _)| (*path).to_owned())
        .chain(declared.iter().cloned())
        .chain(ledger.postimages.keys().cloned()).collect::<Vec<_>>();
    let identities = crate::scope::ownership_path_identity_keys(root, &paths)?;
    let by_path = paths.iter().zip(&identities)
        .map(|(path, key)| (path.as_str(), key.as_str())).collect::<BTreeMap<_, _>>();
    let key_of = |path: &str| by_path[path];
    let mut declared_keys = BTreeSet::new();
    for path in declared {
        if !declared_keys.insert(key_of(path)) {
            return Err(StoreError::InvalidAssignment(format!("duplicate declared change {path}")));
        }
    }
    let observed = changed.iter().map(|(path, _)| key_of(path)).collect::<BTreeSet<_>>();
    let written = ledger.postimages.iter().map(|(path, hash)| (key_of(path), hash)).collect::<BTreeMap<_, _>>();
    // The patch is known. What the file holds now is not, as it is too large to hash.
    for (path, _) in changed.iter().filter(|(path, _)| written.contains_key(key_of(path))) {
        if after.why_unhashed(path).is_some() {
            draft.risks.push(large_after_patch(path));
        }
    }
    if !ledger.complete() {
        // Without ownership evidence, keep the existing unattributed, all-delta
        // comparison and enforce the contract conservatively on every operation.
        for (path, _) in &changed {
            authorizer.authorize(path)?;
        }
        if observed != declared_keys {
            let expected = changed.iter().map(|(path, _)| *path).collect::<Vec<_>>();
            let unobserved = declared.iter().filter(|path| !observed.contains(key_of(path)));
            let reasons = why_not_observed(unobserved, before, after);
            return Err(StoreError::InvalidAssignment(declared_changes_must_match_delta(&expected, declared) + &reasons));
        }
        return Ok(());
    }
    // In build output only the patch record shows what this attempt wrote.
    let unread = |path: &str| !observed.contains(key_of(path)) && (before.is_unread(path) || after.is_unread(path));
    for path in ledger.postimages.keys().filter(|path| unread(path)) {
        authorizer.authorize(path)?;
        if !declared_keys.contains(key_of(path)) {
            draft.declared_changes.push(host_recorded::patched(path.clone()));
        }
    }
    let unchanged = declared.iter()
        .filter(|path| !observed.contains(key_of(path)) && !(unread(path) && written.contains_key(key_of(path))))
        .collect::<Vec<_>>();
    if !unchanged.is_empty() {
        let reasons = why_not_observed(unchanged.iter().copied(), before, after);
        return Err(StoreError::InvalidAssignment(declared_changes_unobserved(unchanged, observed) + &reasons));
    }
    let unattributed = declared.iter().filter(|path| !written.contains_key(key_of(path))).collect::<Vec<_>>();
    if !unattributed.is_empty() {
        return Err(StoreError::InvalidAssignment(declared_changes_not_patched(unattributed)));
    }
    let mut unattributed = Vec::new();
    for (path, operation) in changed {
        let key = key_of(path);
        let Some(last_write) = written.get(key) else {
            unattributed.push(path);
            continue;
        };
        // Typed prohibitions govern this actor's patches, not workspace drift
        // that the complete host ledger separates from them.
        authorizer.authorize(path)?;
        let live = after.entries.binary_search_by(|entry| entry.path.as_str().cmp(path))
            .ok().and_then(|index| after.entries[index].content_hash.as_deref());
        if after.why_unhashed(path).is_some() {
            if !declared_keys.contains(key) {
                draft.declared_changes.push(host_recorded::patched(path.to_owned()));
            }
        } else if last_write.as_deref() != live {
            // Something changed this endpoint again. The patch is known, but
            // the operation from dispatch to handoff is not this patch's.
            draft.risks.push(changed_after_patch(path));
            if !declared_keys.contains(key) {
                draft.declared_changes.push(host_recorded::patched(path.to_owned()));
            }
        } else if !declared_keys.contains(key) {
            draft.declared_changes.push(host_recorded::change(path, operation));
        }
    }
    if !unattributed.is_empty() {
        draft.risks.push(unattributed_changes_note(listed(&unattributed)));
    }
    Ok(())
}
