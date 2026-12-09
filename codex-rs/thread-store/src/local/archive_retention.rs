use super::LocalThreadStore;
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
}
