//! Owns bringing the index row up to the history accepted by the writer.

use tracing::warn;

use crate::StoredThreadHistory;
use crate::ThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::UpdateThreadMetadataParams;
use crate::thread_metadata_sync::PendingThreadMetadataPatch;
use crate::thread_metadata_sync::ThreadMetadataSync;
use super::LiveThread;

impl LiveThread {
    pub(super) async fn queue_creation_settings(&self, sync: &mut ThreadMetadataSync) -> ThreadStoreResult<()> {
        if sync.creation_settings.is_none() {
            return Ok(());
        }
        // Resolve a cancelled previous append before deciding whether another
        // snapshot is needed. Recovery observes any already accepted settings.
        self.recover_uncertain_metadata(sync).await?;
        let Some(settings) = sync.creation_settings.as_deref() else {
            return Ok(());
        };
        if sync.publication.is_none() {
            sync.publication = self.thread_store.begin_rollout_publication(self.thread_id).await?;
        }
        sync.history_observation_uncertain = true;
        sync.append_ordering_uncertain = true;
        self.thread_store
            .append_persisted_items_ordered_with_origins(
                self.thread_id,
                std::slice::from_ref(settings),
                codex_rollout::DiagnosticOriginSource::Fresh(self.thread_id),
            )
            .await?;
        sync.append_ordering_uncertain = false;
        sync.history_observation_uncertain = false;
        if let Some(settings) = sync.creation_settings.take() {
            sync.observe_appended_items(
                std::slice::from_ref(settings.as_ref()),
                crate::types::ThreadGitInfoOrigin::LiveObservation,
            );
        }
        Ok(())
    }

    pub(super) async fn settle_due_metadata_after_barrier(
        &self,
        sync: &mut ThreadMetadataSync,
    ) -> ThreadStoreResult<()> {
        self.settle_uncertain_history_after_barrier(sync).await?;
        let update = sync.take_due_pending_update_for_existing_history();
        self.apply_pending_metadata_update(sync, update).await
    }

    pub(super) async fn recover_uncertain_metadata(&self, sync: &mut ThreadMetadataSync) -> ThreadStoreResult<()> {
        if !sync.history_observation_uncertain {
            return Ok(());
        }
        if !self.writer_retired.load(std::sync::atomic::Ordering::Acquire) {
            self.thread_store.flush_thread(self.thread_id).await?;
        }
        self.settle_uncertain_history_after_barrier(sync).await
    }

    pub(super) async fn settle_uncertain_history_after_barrier(
        &self,
        sync: &mut ThreadMetadataSync,
    ) -> ThreadStoreResult<()> {
        self.recover_uncertain_history_after_barrier(
            sync,
            /*include_archived*/ true,
            /*require_history*/ false,
        )
        .await
        .map(drop)
    }

    // Called by the canonical append owner only after the store made the
    // accepted prefix readable. Recover both projections from the same read;
    // never replay the ambiguous batch or issue a second writer barrier here.
    pub(super) async fn recover_uncertain_history_after_barrier(
        &self,
        sync: &mut ThreadMetadataSync,
        include_archived: bool,
        require_history: bool,
    ) -> ThreadStoreResult<Option<StoredThreadHistory>> {
        sync.append_ordering_uncertain = false;
        if !sync.history_observation_uncertain && !require_history {
            return Ok(None);
        }

        let history = match self.load_history(include_archived).await {
            Ok(history) => history,
            // A flush with no accepted items can leave a lazy rollout without
            // a file. Preserve metadata deferral, but don't publish a terminal
            // result without the authoritative history.
            Err(ThreadStoreError::RolloutNotMaterialized { path, .. })
                if !require_history && matches!(tokio::fs::try_exists(&path).await, Ok(false)) =>
            {
                sync.clear_live_git_attempts();
                sync.history_observation_uncertain = false;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };

        if sync.history_observation_uncertain {
            sync.observe_recovered_history(&history.items);
        }
        self.recover_terminal_index(&history.items);
        sync.history_observation_uncertain = false;
        Ok(Some(history))
    }

    pub(super) async fn apply_pending_metadata_update(
        &self,
        metadata_sync: &mut ThreadMetadataSync,
        update: Option<PendingThreadMetadataPatch>,
    ) -> ThreadStoreResult<()> {
        if let Some(PendingThreadMetadataPatch { patch, receipt }) = update {
            let applied = self
                .thread_store
                .update_thread_metadata_applied(UpdateThreadMetadataParams {
                    thread_id: self.thread_id,
                    patch,
                    include_archived: true,
                })
                .await;
            if matches!(
                &applied,
                Ok(true) | Err(ThreadStoreError::GitCompatibilityPending { .. })
            ) {
                // Once SQLite commits, the store owns recovery; never replay this patch.
                metadata_sync.mark_pending_update_applied(receipt);
            }
            applied?;
        }
        self.settle_rollout_publication(metadata_sync).await;
        Ok(())
    }

    /// Every barrier ends here. Retire this owner's witness once the index covers
    /// all that it published; a failure only leaves it for the maintenance owner.
    async fn settle_rollout_publication(&self, metadata_sync: &mut ThreadMetadataSync) {
        let Some(generation) = metadata_sync.publication else {
            return;
        };
        if !metadata_sync.index_settled() {
            return;
        }
        match self
            .thread_store
            .settle_rollout_publication(self.thread_id, generation)
            .await
        {
            Ok(()) => metadata_sync.publication = None,
            Err(error) => warn!(
                target: super::LOG_TARGET, thread_id = %self.thread_id,
                %error,
                "rollout publication witness remains pending"
            ),
        }
    }
}
