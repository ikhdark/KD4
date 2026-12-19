//! Hold transaction ownership across publication, rollback and settlement.
mod mutation;
mod publication;

use std::collections::HashMap;
use std::collections::HashSet;
use std::io;

use anyhow::Context;
use anyhow::Result;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;

use crate::AppliedPatchDelta;
use crate::AppliedPatchFileChange;
use crate::ApplyPatchAction;
use crate::ApplyPatchError;
use crate::ApplyPatchFailure;
use crate::ApplyPatchFileChange;
use crate::FileRevisionGuard;
use crate::Hunk;
use crate::IoError;
use crate::PreflightConflicts;
use crate::check_patch_cancelled;
use crate::placeholder;
use crate::preflight::capture_destination_preimages_interruptible;
use crate::preflight::endpoints;
use crate::preflight::ensure_rebased_updates_keep_their_sites;
use crate::preflight::finish_preflight;
use crate::preflight::preflight_hunks_interruptible;
use crate::preflight::validate_revision_guards_interruptible;
use crate::transaction;
use mutation::PatchRecoveryRequired;
use mutation::conditional_mutation_with_retention;
use mutation::rollback_committed_changes;
use publication::apply_hunks_to_files;

#[expect(
    clippy::too_many_arguments,
    reason = "Patch application threads output sinks, filesystem, sandbox, and cancellation"
)]
pub(super) async fn apply_hunks_with_verified_action(
    hunks: &[Hunk],
    revision_guards: &[FileRevisionGuard],
    cwd: &PathUri,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    action: &ApplyPatchAction,
) -> Result<AppliedPatchDelta, ApplyPatchFailure> {
    let mut delta = AppliedPatchDelta::unattempted(hunks, cwd);
    let mut retained_deletions = RetainedDeletions::new();
    let mut created_parents = CreatedParentJournal::default();
    // Keep endpoint ownership alive through failure reconciliation and rollback,
    // not just the successful write path. Preflight has no filesystem effects.
    let mut _transaction = None;
    let result = async {
        check_patch_cancelled(is_cancelled)?;
        if hunks.is_empty() {
            anyhow::bail!("No files were modified.");
        }
        let endpoints::MutationEndpoints { previous_updates, resolved, conflicts } =
            endpoints::resolve_mutation_endpoints(hunks, cwd, fs, sandbox, is_cancelled).await?;
        // A verified action can acquire new aliases before admission.
        finish_preflight(conflicts)?;
        _transaction = transaction::acquire(hunks, revision_guards, cwd, fs, sandbox, Some(&resolved), is_cancelled).await?;
        validate_revision_guards_interruptible(revision_guards, cwd, fs, sandbox, is_cancelled).await?;
        let destinations = capture_destination_preimages_interruptible(hunks, cwd, fs, sandbox, is_cancelled).await?;
        anyhow::ensure!(destinations == action.destination_preimages,
            "patch destination changed after verification; no files were changed");
        let prepared = preflight_hunks_interruptible(
            hunks, &previous_updates, cwd, fs, sandbox, is_cancelled, Some(&action.prepared),
            PreflightConflicts::default(),
        ).await?;
        for (path, change) in action.changes() {
            check_patch_cancelled(is_cancelled)?;
            if let ApplyPatchFileChange::Delete { content } = change {
                anyhow::ensure!(fs.read_file_text(path, sandbox).await? == *content,
                    "delete source changed after verification; refusing to delete {path}");
                let index = hunks.iter().position(|hunk| hunk.resolve_path(cwd).ok().as_ref() == Some(path))
                    .context("verified delete is missing from patch")?;
                anyhow::ensure!(prepared[index].as_ref().is_some_and(|source| source.original_contents.as_ref() == content),
                    "delete source changed during preparation; refusing to delete {path}");
            }
        }
        ensure_rebased_updates_keep_their_sites(hunks, cwd, &previous_updates, &prepared, action)?;
        apply_hunks_to_files(hunks, revision_guards, cwd, fs, sandbox, &mut delta, &mut retained_deletions, &mut created_parents, prepared, &destinations, is_cancelled).await
    }
    .await;
    match result {
        Ok(()) => {
            // Settlement is after all hunks commit. Never roll back after some
            // originals have been discarded; retain failed cleanup locators.
            let mut errors = Vec::new();
            let settlements = std::mem::take(&mut created_parents.leases).into_iter()
                .map(|(path, parents)| (path, parents.settle(/*rollback*/ false)))
                .collect::<Vec<_>>();
            for (path, settlement) in settlements {
                if let Err(error) = settlement.await {
                    errors.push(format!("parent custody at {path}: {error}"));
                }
            }
            for (path, files) in retained_deletions {
                for (file, content) in files {
                let retained_path = file.path.clone();
                if let Err(error) = conditional_mutation_with_retention(
                    fs, &path, Some(&content), None,
                    codex_exec_server::FileMutationRetention::DiscardDeleted(file),
                    sandbox, &mut delta.exact, &mut delta.manifest,
                ).await {
                    errors.push(format!("{error:#}; original object retained at {}", retained_path.display()));
                }
                }
            }
            if !errors.is_empty() {
                let error = io::Error::other(format!("patch committed, but filesystem settlement requires recovery: {}", errors.join("; ")));
                let _ = writeln!(stderr, "{error}\n{}", delta.failure_summary());
                return Err(ApplyPatchFailure::new(error.into(), delta));
            }
            let summary = if delta.is_exact() && delta.is_empty() {
                writeln!(stdout, "Success. unchanged: no file bytes were written.")
            } else {
                print_committed_summary(hunks, cwd, &delta, stdout)
            };
            if let Err(error) = summary {
                let _ = write!(stderr, "{error}\n{}", delta.failure_summary());
                return Err(ApplyPatchFailure::new(ApplyPatchError::from(error), delta));
            }
            for entry in delta.manifest() {
                for cleanup in entry.cleanup_required {
                    let _ = writeln!(
                        stderr,
                        "Mutation committed at {}; cleanup required at {}: {}. Do not replay the write.",
                        entry.path, cleanup.retained_path, cleanup.message
                    );
                }
            }
            placeholder::advise(&delta, stdout);
            Ok(delta)
        }
        Err(error) => {
            // Record the failed endpoint before rollback changes the receipt phase.
            if let Some(error) = error.downcast_ref::<ApplyPatchError>() {
                delta.manifest.reject(error);
            } else {
                delta.manifest.reject(&ApplyPatchError::ComputeReplacements(String::new()));
            }
            delta.manifest.begin_rollback();
            let recovery_path = error
                .downcast_ref::<PatchRecoveryRequired>()
                .map(|recovery| &recovery.path);
            let mut rollback_errors =
                rollback_committed_changes(&mut delta, &mut retained_deletions, fs, sandbox, recovery_path).await;
            delta.manifest.finish_rollback();
            let parent_rollback_errors = created_parents.rollback().await;
            if !parent_rollback_errors.is_empty() {
                // Not all effects are file endpoints: failed removal can
                // leave a directory even when the file delta is empty.
                delta.exact = false;
            }
            rollback_errors.extend(parent_rollback_errors);
            let error = if rollback_errors.is_empty() {
                error
            } else {
                error.context(format!(
                    "rollback incomplete: {}",
                    rollback_errors.join("; ")
                ))
            };
            let msg = format!("{error:#}");
            writeln!(stderr, "{msg}").map_err(|error| {
                ApplyPatchFailure::new(ApplyPatchError::from(error), delta.clone())
            })?;
            write!(stderr, "{}", delta.failure_summary()).map_err(|error| {
                ApplyPatchFailure::new(ApplyPatchError::from(error), delta.clone())
            })?;
            let error = match error.downcast::<ApplyPatchError>() {
                Ok(error) => error,
                Err(error) => match error.downcast::<std::io::Error>() {
                    Ok(source) => ApplyPatchError::IoError(IoError {
                        context: msg,
                        source,
                    }),
                    Err(error) => ApplyPatchError::IoError(IoError {
                        context: msg,
                        source: std::io::Error::other(error),
                    }),
                },
            };
            Err(ApplyPatchFailure::new(error, delta))
        }
    }
}

type RetainedDeletions = HashMap<PathUri, Vec<(codex_exec_server::RetainedFile, String)>>;
type CreatedParentLease = (PathUri, Box<dyn codex_exec_server::PatchParentsLease>);

#[derive(Default)]
struct CreatedParentJournal {
    leases: Vec<CreatedParentLease>,
    // When set, reaching NotFound in publication must not request new
    // remote custody after earlier file hunks may already have committed.
    prepared_before_publication: bool,
}

impl CreatedParentJournal {
    async fn prepare_remote(
        &mut self,
        hunks: &[Hunk],
        cwd: &PathUri,
        destinations: &HashMap<PathUri, Option<String>>,
        fs: &dyn ExecutorFileSystem,
        sandbox: Option<&FileSystemSandboxContext>,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        if destinations.is_empty() {
            return Ok(());
        }
        check_patch_cancelled(is_cancelled)?;
        let Some(preparation) = fs.begin_patch_parent_preparation(sandbox).await? else {
            return Ok(());
        };
        self.prepared_before_publication = true;
        let mut seen = HashSet::new();
        for hunk in hunks {
            check_patch_cancelled(is_cancelled)?;
            let path = match hunk {
                Hunk::AddFile { .. } => hunk.resolve_path(cwd)?,
                Hunk::UpdateFile { move_path: Some(path), .. } => cwd.join(&path.to_string_lossy())?,
                _ => continue,
            };
            if !destinations.get(&path).is_some_and(Option::is_none) {
                continue;
            }
            if let Some(parent) = path.parent()
                && seen.insert(parent.clone())
                && let Some(lease) = preparation.prepare_missing_parent(&parent).await
                    .with_context(|| format!("Could not prepare parent custody for {path} before file publication"))?
            {
                self.leases.push((parent, lease));
            }
        }
        Ok(())
    }

    async fn rollback(&mut self) -> Vec<String> {
        if self.leases.is_empty() {
            return Vec::new();
        }
        let leases = std::mem::take(&mut self.leases);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Self::rollback_in_order(leases).await;
        };
        // A dropped waiter must not turn ordered cleanup into competing
        // per-lease Drop hooks. The executor task retains the entire journal.
        runtime.spawn(Self::rollback_in_order(leases)).await.unwrap_or_else(|error| {
            vec![format!("parent cleanup did not settle: {error}")]
        })
    }

    async fn rollback_in_order(leases: Vec<CreatedParentLease>) -> Vec<String> {
        // File rollback precedes this on the normal failure path. Across
        // hunks, later creations can be children of earlier ones.
        let mut errors = Vec::new();
        for (path, parents) in leases.into_iter().rev() {
            if let Err(error) = parents.settle(/*rollback*/ true).await {
                errors.push(format!("parent cleanup at {path}: {error}"));
            }
        }
        errors
    }
}

impl Drop for CreatedParentJournal {
    fn drop(&mut self) {
        if !self.leases.is_empty()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let leases = std::mem::take(&mut self.leases);
            drop(runtime.spawn(async move {
                for error in Self::rollback_in_order(leases).await {
                    tracing::warn!(target: crate::PATCH_LOG_TARGET, %error, "abandoned patch parent cleanup incomplete");
                }
            }));
        }
    }
}

fn print_committed_summary(
    hunks: &[Hunk],
    cwd: &PathUri,
    delta: &AppliedPatchDelta,
    out: &mut impl std::io::Write,
) -> io::Result<()> {
    let requested: HashMap<_, _> = hunks.iter()
        .filter_map(|hunk| Some((hunk.resolve_path(cwd).ok()?, hunk)))
        .collect();
    writeln!(out, "Success. Updated the following files:")?;
    let mut printed = HashSet::new();
    for change in &delta.changes {
        let path = requested.get(&change.path_uri).map_or(change.path.as_path(), |hunk| hunk.source_path());
        match &change.change {
            AppliedPatchFileChange::Add { .. } => writeln!(out, "A {}", path.display())?,
            AppliedPatchFileChange::Delete { .. } => writeln!(out, "D {}", path.display())?,
            AppliedPatchFileChange::Update { move_path: Some(dest), .. } => {
                let dest = match requested.get(&change.path_uri) {
                    Some(Hunk::UpdateFile { move_path: Some(dest), .. }) => dest,
                    _ => dest,
                };
                writeln!(out, "M {} -> {}", path.display(), dest.display())?;
            }
            AppliedPatchFileChange::Update { move_path: None, .. } => {
                let key = delta.endpoint_identities.get(&change.path).cloned()
                    .unwrap_or_else(|| change.path_uri.to_string());
                if printed.insert(key) {
                    writeln!(out, "M {}", path.display())?;
                }
            }
        }
    }
    Ok(())
}
