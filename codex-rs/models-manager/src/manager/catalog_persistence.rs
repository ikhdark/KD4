//! Owns writing an accepted catalog to the disk cache.

use codex_protocol::openai_models::ModelInfo;
use tracing::error;

use super::CatalogScope;
use super::OpenAiModelsManager;
use super::RefreshGate;
use super::super::cache::CacheWriteOutcome;

#[derive(Debug)]
pub(super) struct PendingCatalogPersistence {
    scope: CatalogScope,
    renewal: bool,
    write: crate::cache::PendingCacheWrite,
}

pub(super) enum CatalogPersistence {
    Save {
        models: Vec<ModelInfo>,
        etag: Option<String>,
    },
    Renew {
        etag: String,
    },
}

impl OpenAiModelsManager {
    /// Validates the write against the observed cache revision before
    /// returning, demoting the in-memory catalog on a conflict exactly as
    /// before. Only the admitted write itself is left to its job.
    pub(super) async fn commit_catalog_persistence(
        &self,
        scope: &CatalogScope,
        client_version: String,
        write_basis: Option<crate::cache::CacheWriteBasis>,
        persistence: CatalogPersistence,
    ) -> Option<PendingCatalogPersistence> {
        let write_basis = write_basis?;
        let (renewal, write) = match persistence {
            CatalogPersistence::Save { models, etag } => (
                false,
                self.persist_catalog(scope, &models, etag, client_version, &write_basis)
                    .await,
            ),
            CatalogPersistence::Renew { etag } => (
                true,
                self.renew_catalog(scope, &etag, &client_version, &write_basis)
                    .await,
            ),
        };
        write.map(|write| PendingCatalogPersistence {
            scope: scope.clone(),
            renewal,
            write,
        })
    }

    /// Waits for the write the previous refresh started and applies the one
    /// outcome that affects memory. The caller holds the refresh gate, so no
    /// publication can have replaced the catalog this write belongs to.
    pub(super) async fn settle_catalog_persistence(&self, gate: &mut RefreshGate) {
        let Some(pending) = gate.pending_persistence.as_mut() else {
            return;
        };
        // The entry stays in the gate until the wait returns, so a cancelled
        // refresh leaves it for the next one.
        let written = pending.write.finish().await;
        let Some(pending) = gate.pending_persistence.take() else {
            return;
        };
        if let Err(err) = written
            && pending.renewal
            && err.kind() == std::io::ErrorKind::InvalidData
        {
            self.mark_memory_unconfirmed(&pending.scope).await;
        }
    }

    async fn persist_catalog(
        &self,
        scope: &CatalogScope,
        models: &[ModelInfo],
        etag: Option<String>,
        version: String,
        write_basis: &crate::cache::CacheWriteBasis,
    ) -> Option<crate::cache::PendingCacheWrite> {
        match self.cache_manager
            .persist_cache_for_identity_outcome(models, etag, version, &scope.identity, write_basis)
            .await
        {
            CacheWriteOutcome::Written(write) => Some(write),
            CacheWriteOutcome::RevisionConflict => {
                self.mark_memory_unconfirmed(scope).await;
                None
            }
            CacheWriteOutcome::IdentityChanged | CacheWriteOutcome::IoFailure => None,
        }
    }

    async fn renew_catalog(
        &self,
        scope: &CatalogScope,
        etag: &str,
        version: &str,
        write_basis: &crate::cache::CacheWriteBasis,
    ) -> Option<crate::cache::PendingCacheWrite> {
        match self
            .cache_manager
            .renew_cache_ttl_for_identity_if_unchanged(version, etag, &scope.identity, write_basis)
            .await
        {
            Ok(write) => write,
            Err(err) => {
                error!(target: super::LOG_TARGET, "failed to renew cache TTL after conditional refresh: {err}");
                if err.kind() == std::io::ErrorKind::InvalidData {
                    self.mark_memory_unconfirmed(scope).await;
                }
                None
            }
        }
    }
}
