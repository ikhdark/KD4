//! Owns directory leases for parents created by a patch until they settle.

use std::collections::HashMap;
use std::collections::HashSet;

use anyhow::Context;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;

use crate::Hunk;
use crate::check_patch_cancelled;

type CreatedParentLease = (PathUri, Box<dyn codex_exec_server::PatchParentsLease>);

#[derive(Default)]
pub(super) struct CreatedParentJournal {
    pub(super) leases: Vec<CreatedParentLease>,
    // When set, reaching NotFound in publication must not request new
    // remote custody after earlier file hunks may already have committed.
    pub(super) prepared_before_publication: bool,
}

impl CreatedParentJournal {
    pub(super) async fn prepare_remote(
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
            let Some(path) = hunk.resolve_destination(cwd)? else {
                continue;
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

    pub(super) async fn rollback(&mut self) -> Vec<String> {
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
