//! Owns settling or abandoning the parent directories created for a patch.

use tokio::io;

use codex_file_system::ExecutorFileSystemFuture;
use crate::PatchParentsLease;

pub(super) struct LocalPatchParentsLease {
    pub(super) created: Option<codex_file_system::CreatedPatchParents>,
    pub(super) runtime: tokio::runtime::Handle,
}

impl PatchParentsLease for LocalPatchParentsLease {
    fn settle(mut self: Box<Self>, rollback: bool) -> ExecutorFileSystemFuture<'static, ()> {
        if !rollback {
            // A successful transaction keeps every parent immediately, even
            // if the caller is interrupted before polling settlement futures.
            drop(self.created.take());
            return Box::pin(async { Ok(()) });
        }
        // Dropping an unpolled rollback still triggers abandoned-attempt cleanup.
        Box::pin(async move {
            let Some(created) = self.created.take() else {
                return Ok(());
            };
            self.runtime.spawn_blocking(move || created.rollback())
                .await
                .map_err(io::Error::other)?
        })
    }
}

impl Drop for LocalPatchParentsLease {
    fn drop(&mut self) {
        if let Some(created) = self.created.take() {
            // Covers abandoned callers after native creation won but before
            // they received the lease. Never block a transport/async thread.
            drop(self.runtime.spawn_blocking(move || {
                if let Err(error) = created.rollback() {
                    tracing::warn!(target: super::LOG_TARGET, %error, "abandoned patch parent rollback incomplete");
                }
            }));
        }
    }
}
