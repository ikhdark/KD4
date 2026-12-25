//! Owns directory leases for parents created by a patch until they settle.

use codex_utils_path_uri::PathUri;

type CreatedParentLease = (PathUri, Box<dyn codex_exec_server::PatchParentsLease>);

#[derive(Default)]
pub(super) struct CreatedParentJournal {
    pub(super) leases: Vec<CreatedParentLease>,
}

impl CreatedParentJournal {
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
