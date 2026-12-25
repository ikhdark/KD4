//! Owns whether the account's workspace allows plugins at all.

use std::sync::Arc;

use super::PluginsManager;

pub(super) type WorkspacePolicy = Box<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync>;

impl PluginsManager {
    /// Bind the host's account-aware settings reader before loading plugins. The host
    /// owns the settings cache and the distinction between denial and a failed read.
    pub fn set_workspace_policy<F, Fut>(&self, policy: F, changed: Arc<dyn Fn() + Send + Sync>)
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = bool> + Send + 'static,
    {
        self.workspace_changed.get_or_init(|| changed);
        self.workspace_policy.get_or_init(|| Box::new(move || Box::pin(policy())));
    }

    pub async fn workspace_plugins_enabled(&self) -> bool {
        let Some(policy) = self.workspace_policy.get() else {
            return true;
        };
        loop {
            use std::sync::atomic::Ordering;
            let generation = self.remote_installed_plugins_cache_generation.load(Ordering::Acquire);
            let revision = self.workspace_access.borrow().revision;
            let allowed = policy().await;
            // Do not publish a late observation over a newer decision. Retry
            // through the host reader, which reacquires the current account.
            let mut stale = false;
            let changed = self.workspace_access.send_if_modified(|state| {
                stale = state.revision != revision
                    || self.remote_installed_plugins_cache_generation.load(Ordering::Acquire) != generation;
                if stale || state.enabled == allowed {
                    return false;
                }
                state.enabled = allowed;
                state.revision = state.revision.wrapping_add(1);
                true
            });
            if stale {
                continue;
            }
            if changed && let Some(changed) = self.workspace_changed.get() {
                // The shared settings cache may observe a change after startup.
                // Reconcile previously published hooks and managers as for a plugin toggle.
                changed();
            }
            return allowed;
        }
    }

    pub fn workspace_access(&self) -> tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy> {
        self.workspace_access.subscribe()
    }
}
