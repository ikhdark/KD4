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

fn declared_changes_by_another_writer(claimed_foreign: impl std::fmt::Debug) -> String {
    format!("receipt declares source changes not written by this attempt: {claimed_foreign:?}")
}

fn foreign_changes_note(paths: impl std::fmt::Display) -> String {
    format!("Scoped paths changed since dispatch by another writer, not by this attempt and not declared in this receipt: {paths}")
}

fn changed_after_patch(path: &str) -> String {
    format!("This attempt patched {path}, but the file changed again after its last patch: by a command of this attempt or by another writer. Check the net change before attributing it.")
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

    let written = ledger.complete().then_some(&ledger.postimages);
    let paths = changed.iter().map(|(path, _)| (*path).to_owned())
        .chain(declared.iter().cloned())
        .chain(written.into_iter().flat_map(|rows| rows.keys()).cloned()).collect::<Vec<_>>();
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
    let Some(written) = written else {
        // Without ownership evidence, keep the existing unattributed, all-delta
        // comparison and enforce the contract conservatively on every operation.
        for (path, _) in &changed {
            authorizer.authorize(path)?;
        }
        if observed != declared_keys {
            let expected = changed.iter().map(|(path, _)| *path).collect::<Vec<_>>();
            return Err(StoreError::InvalidAssignment(declared_changes_must_match_delta(&expected, declared)));
        }
        return Ok(());
    };
    let unchanged = declared.iter().filter(|path| !observed.contains(key_of(path))).collect::<Vec<_>>();
    if !unchanged.is_empty() {
        return Err(StoreError::InvalidAssignment(declared_changes_unobserved(unchanged, observed)));
    }
    let written = written.iter().map(|(path, hash)| (key_of(path), hash)).collect::<BTreeMap<_, _>>();
    let claimed_foreign = declared.iter().filter(|path| !written.contains_key(key_of(path))).collect::<Vec<_>>();
    if !claimed_foreign.is_empty() {
        return Err(StoreError::InvalidAssignment(declared_changes_by_another_writer(claimed_foreign)));
    }
    let mut foreign = Vec::new();
    for (path, operation) in changed {
        let key = key_of(path);
        let Some(last_write) = written.get(key) else {
            foreign.push(path);
            continue;
        };
        // Typed prohibitions govern this actor's mutations, not another
        // writer's workspace drift when the complete host ledger separates it.
        authorizer.authorize(path)?;
        let live = after.entries.binary_search_by(|entry| entry.path.as_str().cmp(path))
            .ok().and_then(|index| after.entries[index].content_hash.as_deref());
        if last_write.as_deref() != live {
            // A formatter that this attempt ran or a second writer changed this endpoint. The
            // patch is known, but the operation from dispatch to handoff is not this patch's.
            draft.risks.push(changed_after_patch(path));
            if !declared_keys.contains(key) {
                draft.declared_changes.push(host_recorded::patched(path.to_owned()));
            }
        } else if !declared_keys.contains(key) {
            draft.declared_changes.push(host_recorded::change(path, operation));
        }
    }
    if !foreign.is_empty() {
        const LISTED: usize = 12;
        let mut note = foreign_changes_note(foreign.iter().take(LISTED).copied().collect::<Vec<_>>().join(", "));
        if foreign.len() > LISTED {
            note.push_str(&format!(", and {} more", foreign.len() - LISTED));
        }
        draft.risks.push(note);
    }
    Ok(())
}
