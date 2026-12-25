//! Logout, lifecycle-guarded retirement and publication after a failed delete.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::AuthDotJson;
use super::AuthLoadFailure;
use super::AuthManager;
use super::CodexAuth;
use crate::auth::revoke::revoke_auth_tokens;
use crate::auth::storage::AuthStorage;
use crate::auth::storage::create_auth_storage;
use crate::outbound_proxy::AuthRouteConfig;

const REVOKE_FAILED: &str = "failed to revoke auth tokens during logout";

/// Delete the auth.json file inside `codex_home` if it exists. Returns `Ok(true)`
/// if a file was removed, `Ok(false)` if no auth file was present.
pub fn logout(codex_home: &Path) -> std::io::Result<bool> {
    create_auth_storage(codex_home.to_path_buf()).delete()
}

pub async fn logout_with_revoke(
    codex_home: &Path,
    auth_route_config: &AuthRouteConfig,
) -> std::io::Result<bool> {
    let snapshot = PreparedAuthLogout::capture_async(codex_home).await?;
    if let Err(err) = revoke_auth_tokens(snapshot.auth(), auth_route_config).await {
        tracing::warn!(target: "codex_login::auth::manager", "{REVOKE_FAILED}: {err}");
    }
    let (removed, changed) = tokio::task::spawn_blocking(move || snapshot.retire())
        .await
        .map_err(std::io::Error::other)??;
    if changed {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "authentication changed during logout; newer credentials were not deleted",
        ));
    }
    Ok(removed)
}

/// Keeps credentials and lifecycle from the same locked read. The storage
/// owner fences retirement; no lock crosses revocation I/O.
struct PreparedAuthLogout {
    storage: Arc<AuthStorage>,
    auth: Option<AuthDotJson>,
}

impl PreparedAuthLogout {
    async fn capture_async(codex_home: &Path) -> std::io::Result<Self> {
        let home = codex_home.to_path_buf();
        tokio::task::spawn_blocking(move || Self::capture(&home))
            .await
            .map_err(std::io::Error::other)?
    }

    fn capture(codex_home: &Path) -> std::io::Result<Self> {
        let storage = create_auth_storage(codex_home.to_path_buf());
        let auth = storage.load()?;
        Ok(Self { storage, auth })
    }

    fn auth(&self) -> Option<&AuthDotJson> {
        self.auth.as_ref()
    }

    fn lifecycle(&self) -> Option<String> {
        self.storage.lifecycle_id()
    }

    fn retire(&self) -> std::io::Result<(bool, bool)> {
        let mut removed = false;
        let mut changed = false;
        match self.storage.delete_if_lifecycle_unchanged() {
            Ok(value) => removed = value,
            // Replacement logins, even with identical credentials, belong
            // to a newer lifecycle and must survive this logout.
            Err(err) if crate::auth::storage::is_auth_changed(&err) => changed = true,
            Err(err) => return Err(err),
        }
        Ok((removed, changed))
    }
}

impl AuthManager {
    /// Log out by deleting the on‑disk auth.json (if present). Returns Ok(true)
    /// if a file was removed, Ok(false) if no auth file existed. On success,
    /// reloads the in‑memory auth cache so callers immediately observe the
    /// unauthenticated state.
    pub async fn logout(&self) -> std::io::Result<bool> {
        let manager = Self { state: Arc::clone(&self.state) };
        // Keep both the storage commit and its cache publication owned if the
        // calling request is dropped after this phase was admitted.
        tokio::spawn(async move {
            let state = Arc::clone(&manager.state);
            let removed = tokio::task::spawn_blocking(move || {
                let manager = Self { state };
                // Do not hold auth or process-local storage locks during filesystem operations.
                // A store failure leaves the active provider and cache unchanged.
                let removed = logout(&manager.state.codex_home)?;
                manager.set_cached_auth(None);
                Ok::<_, std::io::Error>(removed)
            })
            .await
            .map_err(std::io::Error::other)??;
            manager.reload().await;
            Ok(removed)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub async fn logout_with_revoke(&self) -> std::io::Result<bool> {
        let snapshot = PreparedAuthLogout::capture_async(&self.state.codex_home).await?;
        let retiring_lifecycle = snapshot.lifecycle();
        if let Err(err) = revoke_auth_tokens(snapshot.auth(), &self.state.auth_route_config).await {
            tracing::warn!(target: "codex_login::auth::manager", "{REVOKE_FAILED}: {err}");
        }
        let manager = Self { state: Arc::clone(&self.state) };
        // Keep both the storage commit and its cache publication owned if the
        // calling request is dropped after this phase was admitted.
        tokio::spawn(async move {
            let state = Arc::clone(&manager.state);
            let removed = tokio::task::spawn_blocking(move || {
                let manager = Self { state };
                match snapshot.retire() {
                    Ok((removed, _)) => Ok(removed),
                    Err(err) => {
                        if snapshot.auth().is_some() {
                            // The store may have advanced its revision before reporting a failed
                            // delete. Neither incarnation of the retiring login may publish again.
                            manager.fence_failed_retirement([retiring_lifecycle, snapshot.lifecycle()]);
                        }
                        Err(err)
                    }
                }
            })
            .await
            .map_err(std::io::Error::other)??;
            let _ = manager.reload_after_identity_transition().await;
            Ok(removed)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    fn fence_failed_retirement(&self, lifecycles: [Option<String>; 2]) {
        let Ok(mut cached) = self.state.inner.write() else {
            return;
        };
        let current = cached.auth.as_ref().and_then(CodexAuth::lifecycle_id);
        let mut retires_current = false;
        for lifecycle in lifecycles.into_iter().flatten() {
            retires_current |= current.as_ref() == Some(&lifecycle);
            if !cached.retired_managed_lifecycles.contains(&lifecycle) {
                cached.retired_managed_lifecycles.push(lifecycle);
            }
        }
        if retires_current {
            Self::advance_load_retirement(&mut cached);
            cached.load_error = Some(AuthLoadFailure {
                attempted_at: Instant::now(),
                since: None,
                kind: std::io::ErrorKind::PermissionDenied,
                message: "credential retirement did not finish; log in again".into(),
                file_size_error: None,
            });
            let (changed, _) = self.set_cached_auth_locked(&mut cached, None);
            drop(cached);
            Self::trace_auth_publication(changed);
        }
    }
}
