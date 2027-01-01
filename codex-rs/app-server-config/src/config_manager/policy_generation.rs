//! Owns the fence that ties configuration to the managed policy it was loaded under.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_cloud_config::cloud_config_bundle_loader;
use codex_config::CloudConfigBundleLoader;
use codex_core::config::Config;
use codex_login::AuthManager;
use codex_login::AuthManagerConfig;

use super::ConfigManager;

#[derive(Debug, thiserror::Error)]
#[error("configuration changed before managed policy admission; retry the request")]
pub struct ConfigGenerationChanged;

/// How often a load or a write that another change overtook is done again before the client hears of it.
pub(crate) const MAX_REPEATS: usize = 2;

/// Runs `step` again when the policy generation moved before it published anything.
pub(super) async fn repeat_if_overtaken<T, F: Future<Output = std::io::Result<T>>>(
    mut step: impl FnMut() -> F,
) -> std::io::Result<T> {
    for _ in 0..MAX_REPEATS {
        match step().await {
            Err(err) if is_generation_change(&err) => {}
            result => return result,
        }
    }
    step().await
}

pub(crate) fn is_generation_change(err: &std::io::Error) -> bool {
    err.get_ref().is_some_and(<dyn std::error::Error + Send + Sync>::is::<ConfigGenerationChanged>)
}

#[derive(Clone)]
pub(super) struct CloudConfigLoader {
    pub(super) bundle: CloudConfigBundleLoader,
    // An embedder can supply a bootstrap loader owned by another auth manager.
    // Keep it for startup, but do not use it for a later runtime identity.
    pub(super) supplied_at_startup: bool,
}

impl ConfigManager {
    pub(super) fn current_cloud_config_bundle(&self) -> CloudConfigBundleLoader {
        self.current_cloud_config_loader().bundle
    }

    fn current_cloud_config_loader(&self) -> CloudConfigLoader {
        self.cloud_config_bundle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn replace_cloud_config_bundle_loader(
        &self,
        auth_manager: Arc<AuthManager>,
        chatgpt_base_url: String,
    ) {
        self.install_cloud_config_bundle_loader(
            auth_manager,
            chatgpt_base_url,
            |_| true,
        );
    }

    pub fn policy_generation(&self) -> u64 {
        self.load_generation.load(Ordering::Acquire)
    }

    pub fn validate_policy_generation(&self, generation: u64) -> std::io::Result<()> {
        self.with_current_policy(generation, || ())
    }

    // Generation-only fence for callers that own their own auth admission.
    // Do not call publish_if_current recursively while holding the auth lock.
    pub(super) fn read_policy_generation(
        &self,
        generation: u64,
    ) -> std::io::Result<std::sync::RwLockReadGuard<'_, CloudConfigLoader>> {
        let loader = self
            .cloud_config_bundle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.check_generation_locked(generation)?;
        Ok(loader)
    }

    // The caller must hold the config publication lock (read or write).
    pub(super) fn check_generation_locked(&self, generation: u64) -> std::io::Result<()> {
        if self.policy_generation() != generation {
            return Err(std::io::Error::other(ConfigGenerationChanged));
        }
        Ok(())
    }

    /// Publish the restrictions read from one admitted configuration generation.
    pub fn publish_account_login_restrictions(
        &self,
        generation: u64,
        auth: &AuthManager,
        config: &Config,
    ) -> std::io::Result<bool> {
        self.validate_policy_generation(generation)?;
        auth.check_credential_store_config(config)?;
        // Auth publication takes an auth write lock. Hold just the config
        // publication fence here, not the auth read fence in with_current_policy.
        let _policy = self.read_policy_generation(generation)?;
        auth.set_login_restrictions(
            config.forced_chatgpt_workspace_id.clone(),
            config.allow_chatgpt_login(),
        )
    }

    /// Replaces a cloud-config loader that an auth change has retired. A change
    /// published outside an explicit auth transition (a credential reload, a
    /// load retry, a policy or persistent-failure logout) leaves the loader
    /// bound to the previous policy epoch, and every load through it then fails
    /// with a relogin error for good. The check and the replacement share the
    /// loader lock, so a loader an explicit transition already installed is
    /// never overwritten. Returns whether the loader was replaced.
    pub(super) fn rebind_retired_cloud_config_bundle_loader(
        &self,
        auth_manager: Arc<AuthManager>,
        chatgpt_base_url: String,
        startup_identity_changed: bool,
    ) -> bool {
        let needs_rebind = |loader: &CloudConfigLoader| {
            if loader.supplied_at_startup {
                startup_identity_changed
            } else {
                loader.bundle.validate_current().is_err_and(|error| {
                    error.code() == codex_config::CloudConfigBundleLoadErrorCode::Auth
                })
            }
        };
        if !needs_rebind(&self.current_cloud_config_loader()) {
            return false;
        }
        self.install_cloud_config_bundle_loader(
            auth_manager,
            chatgpt_base_url,
            needs_rebind,
        )
    }

    // Cloud-config publication acquires the loader lock before the auth lock.
    // Build and install the new loader in that same order, so an older loader
    // cannot overwrite a newer one merely because it was delayed before locking.
    fn install_cloud_config_bundle_loader(
        &self,
        auth_manager: Arc<AuthManager>,
        chatgpt_base_url: String,
        should_replace: impl FnOnce(&CloudConfigLoader) -> bool,
    ) -> bool {
        let mut guard = self
            .cloud_config_bundle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !should_replace(&guard) {
            return false;
        }
        // Built only once the replacement is certain: constructing a loader
        // spawns its first bundle fetch. Construction itself awaits nothing.
        let bundle = cloud_config_bundle_loader(
            auth_manager,
            chatgpt_base_url,
            self.codex_home.clone(),
        );
        let previous = std::mem::replace(
            &mut *guard,
            CloudConfigLoader {
                bundle,
                supplied_at_startup: false,
            },
        );
        self.invalidate_load_cache_locked("cloud_config_loader");
        drop(guard);
        // Loader-owned values may have destructors; never run them while a
        // publication lock is held or before the new value invalidates the cache.
        drop(previous);
        true
    }

    pub(crate) fn with_current_policy<T>(
        &self,
        generation: u64,
        publish: impl FnOnce() -> T,
    ) -> std::io::Result<T> {
        let loader = self.read_policy_generation(generation)?;
        loader
            .bundle
            .publish_if_current(publish)
            .map_err(std::io::Error::other)
    }

    /// Commit a staged write and publish its new generation under one policy
    /// fence. The caller already holds the file lock and must own both actions
    /// even if the request that started the commit is canceled.
    pub(crate) fn commit_config_with_current_policy<T>(
        &self,
        generation: u64,
        commit: impl FnOnce() -> anyhow::Result<Option<T>>,
    ) -> std::io::Result<anyhow::Result<Option<T>>> {
        let loader = self
            .cloud_config_bundle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.check_generation_locked(generation)?;

        let mut committed = false;
        let result = loader.bundle.publish_if_current(|| {
            let result = commit();
            committed = matches!(&result, Ok(Some(_)));
            result
        });
        // The auth fence is released; keep the exclusive policy fence until
        // both the persisted config and the cache generation are visible.
        if committed {
            self.invalidate_load_cache_locked("explicit_policy_invalidation");
        }
        result.map_err(std::io::Error::other)
    }
}
