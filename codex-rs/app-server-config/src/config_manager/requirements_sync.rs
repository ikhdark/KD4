//! Owns applying changed managed requirements to running services.

use std::sync::Arc;
use std::time::Duration;

use codex_app_server_transport::RemoteControlHandle;
use codex_app_server_transport::RemoteControlPolicy;
use codex_core::config::Config;
use codex_login::AuthManager;
use codex_login::default_client::set_default_client_residency_requirement;
use tracing::warn;

use super::ConfigManager;

impl ConfigManager {
    async fn sync_default_client_residency_requirement(&self) -> bool {
        let generation = self.policy_generation();
        let policy_handle = self
            .remote_control_handle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let policy_target = match policy_handle {
            Some(handle) => match handle.policy_auth_epoch() {
                Ok(epoch) => Some((handle, epoch)),
                Err(_) => return false,
            },
            None => None,
        };
        match self.load_latest_config(/*fallback_cwd*/ None).await {
            Ok(config) => {
                if self
                    .with_current_policy(generation, || {
                        set_default_client_residency_requirement(config.enforce_residency.value());
                    })
                    .is_err()
                {
                    return false;
                }
                if let Some((handle, epoch)) = policy_target {
                    // update_policy owns its auth-epoch fence. Hold only the
                    // configuration publication fence here, avoiding recursive
                    // acquisition of the auth lock inside publish_if_current.
                    let Ok(_policy) = self.read_policy_generation(generation) else {
                        return false;
                    };
                    return handle.update_policy(epoch, Self::resolved_remote_control_policy(&config));
                }
                true
            }
            Err(err) => {
                warn!(
                    target: super::CONFIG_MANAGER_LOG_TARGET, error = %err,
                    "failed to recheck managed app-server requirements"
                );
                false
            }
        }
    }

    /// Only for a successfully resolved configuration, never repair defaults.
    pub fn resolved_remote_control_policy(config: &Config) -> RemoteControlPolicy {
        if config
            .config_layer_stack
            .requirements()
            .allow_remote_control
            .as_ref()
            .is_some_and(|requirement| !requirement.value)
        {
            RemoteControlPolicy::DisabledByRequirements
        } else {
            RemoteControlPolicy::Allowed
        }
    }

    pub fn bind_remote_control_handle(&self, handle: RemoteControlHandle) {
        *self
            .remote_control_handle
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
    }

    pub fn recheck_remote_policy_after_config_mutation(&self) {
        self.requirements_sync_retry.notify_one();
    }

    pub async fn complete_auth_transition(
        &self,
        auth_manager: Arc<AuthManager>,
        chatgpt_base_url: String,
        http_client_factory: codex_http_client::HttpClientFactory,
    ) {
        self.replace_cloud_config_bundle_loader(
            auth_manager,
            chatgpt_base_url,
            http_client_factory,
        );
        if !self.sync_default_client_residency_requirement().await {
            self.requirements_sync_retry.notify_one();
        }
    }

    /// Re-checks managed requirements whenever the current login completes a missing account
    /// id. Cloud requirements are fetched per account, yet such a completion runs no explicit
    /// auth transition, so remote control holds backend contact for the completed account until
    /// this re-check records a decision for it, and a denial disables remote control.
    ///
    /// The same holds for an identity change that a credential reload publishes on its own
    /// (another process replaced the store, a policy denial or a persistent load failure logged
    /// out, or a failed load recovered): it retires the cloud-config loader, so this task also
    /// rebinds a retired loader and re-checks requirements for the identity that replaced it.
    pub fn recheck_requirements_after_identity_completion(
        self,
        auth_manager: Arc<AuthManager>,
        chatgpt_base_url: String,
        http_client_factory: codex_http_client::HttpClientFactory,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> impl std::future::Future<Output = ()> + Send {
        // Capture both before spawning, not on the first poll: the embedded
        // processor may publish an auth change as soon as it starts.
        let mut auth_changes = auth_manager.auth_change_receiver();
        let startup_epoch = auth_manager
            .with_policy_identity(|identity| identity.current_epoch)
            .ok();
        async move {
            let mut retry_delay = Duration::from_secs(1);
            let mut requirements_sync_pending = false;
            while !shutdown.is_cancelled() {
                let startup_identity_changed = auth_manager
                    .with_policy_identity(|identity| identity.current_epoch)
                    .is_ok_and(|epoch| Some(epoch) != startup_epoch);
                requirements_sync_pending |= self.rebind_retired_cloud_config_bundle_loader(
                    Arc::clone(&auth_manager),
                    chatgpt_base_url.clone(),
                    http_client_factory.clone(),
                    startup_identity_changed,
                );
                if requirements_sync_pending || self.remote_control_policy_recheck_pending() {
                    requirements_sync_pending = !tokio::select! {
                        biased;
                        () = shutdown.cancelled() => return,
                        published = self.sync_default_client_residency_requirement() => published,
                    };
                }
                let pending =
                    requirements_sync_pending || self.remote_control_policy_recheck_pending();
                if !pending {
                    retry_delay = Duration::from_secs(1);
                }
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = self.requirements_sync_retry.notified() => {
                        requirements_sync_pending = true;
                    }
                    () = tokio::time::sleep(retry_delay), if pending => {
                        retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
                    }
                    changed = auth_changes.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }

    fn remote_control_policy_recheck_pending(&self) -> bool {
        self.remote_control_handle
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(RemoteControlHandle::policy_recheck_pending)
    }
}
