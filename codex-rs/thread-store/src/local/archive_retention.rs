use super::LocalThreadStore;
use super::LocalThreadStoreConfig;
use super::delete_thread;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use codex_rollout::StateDbHandle;
use std::sync::Arc;
use std::time::Duration;

impl LocalThreadStore {
    /// Last-store drop cancels future passes; a committed deletion finishes.
    ///
    /// Call from a blocking context: startup reads the retention policy synchronously.
    pub fn with_archive_retention(mut self) -> Self {
        if !codex_rollout::home_retention_enabled(&self.config.codex_home) {
            return self;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return self;
        };
        let config = self.config.clone();
        let state_db = self.state_db.clone();
        let compression_worker = Arc::downgrade(&self.compression_worker);
        let (owner, mut stop) = tokio::sync::watch::channel(());
        self.archive_retention = Some(Arc::new(owner));
        runtime.spawn(async move {
            loop {
                if stop.has_changed().is_err() {
                    break;
                }
                let Some(compressor) = compression_worker.upgrade() else {
                    break;
                };
                if let Err(err) =
                    Self::run_archive_retention(config.clone(), state_db.clone(), compressor).await
                {
                    tracing::warn!(%err, "home retention incomplete");
                }
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(6 * 60 * 60)) => {}
                }
            }
        });
        self
    }

    /// Bound to a private opt-in marker, not enabled for other Codex homes.
    async fn run_archive_retention(
        config: LocalThreadStoreConfig,
        state_db: Option<StateDbHandle>,
        compression_worker: Arc<codex_rollout::RolloutCompressionWorker>,
    ) -> ThreadStoreResult<()> {
        let home = config.codex_home.clone();
        let guard = tokio::task::spawn_blocking(move || {
            if !codex_rollout::home_retention_enabled(&home) {
                return Ok(None);
            }
            let tmp = home.join(".tmp");
            std::fs::create_dir_all(&tmp)?;
            let guard = std::fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(tmp.join("archive-retention.worker.lock"))?;
            match guard.try_lock() {
                Ok(()) => Ok(Some(guard)),
                Err(std::fs::TryLockError::WouldBlock) => Ok(None),
                Err(err) => Err(std::io::Error::from(err)),
            }
        })
        .await
        .map_err(delete_thread::delete_recovery_error)?
        .map_err(delete_thread::delete_recovery_error)?;
        let Some(_guard) = guard else {
            return Ok(());
        };
        let maintenance = Self::with_registered_compression(config, state_db, compression_worker);
        // A crash can strand the sole archive in staging, invisible to the
        // physical candidate scan. Retry even if first-use recovery was busy.
        if let Err(error) = delete_thread::recover_staged_deletes(&maintenance).await {
            tracing::warn!(%error, "staged deletion recovery incomplete before archive expiry");
        }
        delete_thread::expire_archives(&maintenance, chrono::Utc::now().timestamp() - 7 * 86400)
            .await?;
        codex_rollout::collect_home_payloads(&maintenance.config.codex_home)
            .await
            .map_err(|err| ThreadStoreError::Internal {
                message: err.to_string(),
            })?;
        Ok(())
    }
}
