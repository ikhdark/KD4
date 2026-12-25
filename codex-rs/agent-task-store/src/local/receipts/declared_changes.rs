//! Owns the match between declared source changes and the observed dispatch-to-handoff delta.

use std::collections::BTreeSet;

use crate::scope::normalize_repo_path_async;
use super::host_recorded;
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
        if !declared.insert(change.path.clone()) {
            return Err(StoreError::InvalidAssignment(format!("duplicate declared change {}", change.path)));
        }
    }
    if assignment.write_scope.is_empty() {
        if !declared.is_empty() {
            return Err(StoreError::InvalidAssignment(READ_ONLY_DECLARES_NO_CHANGES.into()));
        }
        return Ok(None);
    }
    let before = crate::dispatch_manifest(assignment, attempt.amendment.as_ref())?;
    let scopes = assignment.write_scope.clone();
    let capture_root = canonical_root.clone();
    let after = tokio::task::spawn_blocking(move ||
        crate::capture_source_manifest(Path::new(&capture_root), &scopes))
        .await.map_err(|error| StoreError::CorruptData(error.to_string()))??;
    validate_completion_manifest_delta(Path::new(&canonical_root), assignment, attempt, &before, &after, &declared, draft)?;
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

fn validate_completion_manifest_delta(
    root: &Path,
    assignment: &Assignment,
    attempt: &Attempt,
    before: &crate::SourceManifest,
    after: &crate::SourceManifest,
    declared: &BTreeSet<String>,
    draft: &mut ReceiptDraft,
) -> StoreResult<()> {
    let mut authorizer = crate::write_contract::SourceWriteAuthorizer::new(root, assignment, attempt.amendment.as_ref())?;
    let old = before.entries.iter().map(|entry|
        (entry.path.as_str(), entry.content_hash.as_deref())).collect::<BTreeMap<_, _>>();
    let new = after.entries.iter().map(|entry|
        (entry.path.as_str(), entry.content_hash.as_deref())).collect::<BTreeMap<_, _>>();
    let mut changed = Vec::new();
    // Diff each path once, in canonical order, including creations and deletions.
    let mut paths = old.keys().copied().collect::<BTreeSet<_>>();
    paths.extend(new.keys().copied());
    for path in paths {
        let left = old.get(path).copied().flatten();
        let right = new.get(path).copied().flatten();
        if left == right { continue; }
        let operation = match (left.is_some(), right.is_some()) {
            (false, true) => crate::SourceWriteOperation::Create,
            (true, false) => crate::SourceWriteOperation::Delete,
            _ => crate::SourceWriteOperation::Update,
        };
        changed.push((path, operation));
    }

    let written = draft.host_written_paths.take();
    let paths = changed.iter().map(|(path, _)| (*path).to_owned())
        .chain(declared.iter().cloned())
        .chain(written.iter().flatten().cloned()).collect::<Vec<_>>();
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
    let Some(written) = written.as_ref() else {
        // Without ownership evidence, keep the existing unattributed, all-delta
        // comparison and enforce the contract conservatively on every operation.
        for &(path, operation) in &changed {
            authorizer.authorize(path, operation)?;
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
    let written = written.iter().map(|path| key_of(path)).collect::<BTreeSet<_>>();
    let claimed_foreign = declared.iter().filter(|path| !written.contains(key_of(path))).collect::<Vec<_>>();
    if !claimed_foreign.is_empty() {
        return Err(StoreError::InvalidAssignment(declared_changes_by_another_writer(claimed_foreign)));
    }
    let mut foreign = Vec::new();
    for (path, operation) in changed {
        let key = key_of(path);
        if !written.contains(key) {
            foreign.push(path);
            continue;
        }
        // Typed prohibitions govern this actor's mutations, not another
        // writer's workspace drift when the complete host ledger separates it.
        authorizer.authorize(path, operation)?;
        if !declared_keys.contains(key) {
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
