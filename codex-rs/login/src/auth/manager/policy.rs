//! Login configuration, stored account eligibility and live restriction changes.

use codex_config::ManagedAuthPolicy;
use std::path::PathBuf;

use super::AuthManager;
use super::CodexAuth;
use super::credentials::load_auth;
use crate::outbound_proxy::AuthRouteConfig;

/// Configuration view required to construct a shared [`AuthManager`].
///
/// Implementations should return the auth-related config values for the
/// already-resolved runtime configuration. The primary implementation is
/// `codex_core::config::Config`, but this trait keeps `codex-login` independent
/// from `codex-core`.
pub trait AuthManagerConfig {
    /// Returns the Codex home directory used for auth storage.
    fn codex_home(&self) -> PathBuf;


    /// Returns the workspace IDs that ChatGPT auth should be restricted to, if any.
    fn forced_chatgpt_workspace_id(&self) -> Option<Vec<String>>;

    /// Returns administrator-managed authentication restrictions.
    fn managed_auth_policy(&self) -> ManagedAuthPolicy;

    /// Returns the ChatGPT backend base URL used for first-party backend authorization.
    fn chatgpt_base_url(&self) -> String;

    /// Returns the validated loopback endpoint that serves the Codex Responses
    /// contract in place of ChatGPT, if configured.
    fn openai_base_url(&self) -> Option<String>;

    /// Returns route-selection settings for auth-owned clients.
    fn auth_route_config(&self) -> AuthRouteConfig;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthConfig {
    pub codex_home: PathBuf,
    pub chatgpt_base_url: Option<String>,
    /// Loopback endpoint serving the Codex Responses contract; credentials go
    /// only to this endpoint or to the ChatGPT Codex service.
    pub openai_base_url: Option<String>,
    pub forced_chatgpt_workspace_id: Option<Vec<String>>,
    pub managed_auth_policy: ManagedAuthPolicy,
    pub auth_route_config: AuthRouteConfig,
}

impl AuthConfig {
    /// Capture the complete construction inputs without loading credentials.
    pub fn from_config(config: &impl AuthManagerConfig) -> Self {
        Self {
            codex_home: config.codex_home(),
            chatgpt_base_url: Some(config.chatgpt_base_url()),
            openai_base_url: config.openai_base_url(),
            forced_chatgpt_workspace_id: config.forced_chatgpt_workspace_id(),
            managed_auth_policy: config.managed_auth_policy(),
            auth_route_config: config.auth_route_config(),
        }
    }

    pub fn is_chatgpt_login_allowed(&self) -> bool {
        self.managed_auth_policy
            .allows_chatgpt_login(self.forced_chatgpt_workspace_id.as_deref())
    }

    pub fn effective_chatgpt_workspaces(&self) -> Option<Vec<String>> {
        self.managed_auth_policy
            .effective_chatgpt_workspaces(self.forced_chatgpt_workspace_id.as_deref())
    }

    pub fn validate(&self) -> std::io::Result<()> {
        if self.is_chatgpt_login_allowed() {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "authentication requirements do not permit ChatGPT login",
            ))
        }
    }

    pub fn allows_auth(&self, auth: &CodexAuth) -> bool {
        let workspaces = self.effective_chatgpt_workspaces();
        validate_auth_restrictions(self.is_chatgpt_login_allowed(), workspaces.as_deref(), auth)
            .is_ok()
    }

    pub async fn load_auth(&self) -> std::io::Result<Option<CodexAuth>> {
        let auth = load_auth(&self.codex_home, self.is_chatgpt_login_allowed()).await?;
        Ok(auth.filter(|auth| self.allows_auth(auth)))
    }
}

/// A stored credential rejected by the active login policy. This is a decision
/// about the stored identity, not a transient load failure, so reloads log out
/// instead of keeping the cached identity. Typed because `PermissionDenied`
/// alone can also be a transient Windows sharing or rename failure.
#[derive(Debug)]
pub(super) struct AuthPolicyDenied(pub(super) String);

impl std::fmt::Display for AuthPolicyDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AuthPolicyDenied {}

pub(super) fn is_auth_policy_denial(err: &std::io::Error) -> bool {
    err.get_ref()
        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<AuthPolicyDenied>)
}

pub(super) fn validate_auth_restrictions(
    allow_chatgpt_login: bool,
    expected_workspaces: Option<&[String]>,
    auth: &CodexAuth,
) -> Result<(), String> {
    if !allow_chatgpt_login {
        return Err("authentication requirements do not permit ChatGPT login".to_string());
    }

    let Some(expected_workspaces) = expected_workspaces else {
        return Ok(());
    };
    let actual_workspace = auth.get_account_id().or_else(|| {
        auth.get_token_data()
            .ok()
            .and_then(|tokens| tokens.id_token.chatgpt_account_id)
    });
    if actual_workspace
        .as_ref()
        .is_some_and(|workspace| expected_workspaces.contains(workspace))
    {
        Ok(())
    } else {
        let actual = actual_workspace.unwrap_or_else(|| "unknown".to_string());
        Err(format!(
            "Login is restricted to workspace(s) {}, but current credentials belong to {actual}",
            expected_workspaces.join(", ")
        ))
    }
}

/// Enforces configured login restrictions against the stored account.
pub async fn enforce_login_restrictions(config: &AuthConfig) -> std::io::Result<()> {
    config.validate()?;
    let Some(workspaces) = config.effective_chatgpt_workspaces() else {
        return Ok(());
    };

    let Some(auth) = load_auth(&config.codex_home, /*allow_chatgpt_login*/ true).await? else {
        return Ok(());
    };

    validate_auth_restrictions(
        /*allow_chatgpt_login*/ true,
        Some(&workspaces),
        &auth,
    )
    .map_err(|message| std::io::Error::new(std::io::ErrorKind::PermissionDenied, message))
}

impl AuthManager {
    pub(super) async fn load_auth(&self) -> std::io::Result<Option<CodexAuth>> {
        let (allow_chatgpt_login, effective_chatgpt_workspaces) =
            self.chatgpt_login_restrictions();
        load_auth(&self.state.codex_home, allow_chatgpt_login)
            .await
            .map(|auth| {
                auth.filter(|auth| {
                    validate_auth_restrictions(
                        allow_chatgpt_login,
                        effective_chatgpt_workspaces.as_deref(),
                        auth,
                    )
                    .is_ok()
                })
            })
    }

    pub fn set_forced_chatgpt_workspace_id(&self, workspace_id: Option<Vec<String>>) {
        if let Err(error) = self.update_login_restrictions(workspace_id, /*managed*/ None) {
            tracing::error!(target: "codex_login::auth::manager", %error, "failed to update forced login workspace");
        }
    }

    /// Credential-store ownership is process-scoped; do not report a successful
    /// write to a new `CODEX_HOME` while this manager still reads and retires the old one.
    pub fn check_credential_store_config(
        &self,
        config: &impl AuthManagerConfig,
    ) -> std::io::Result<()> {
        if self.state.codex_home != config.codex_home() {
            return Err(std::io::Error::other(
                "credential-store configuration changed; restart the app server before account operations",
            ));
        }
        Ok(())
    }

    /// Rebind the workspace and managed policy from one resolved configuration.
    /// Restrictions -> cache is the publication order; no IO or await
    /// occurs under these locks. Retire in-flight loads before clearing the cache.
    pub fn set_login_restrictions(
        &self,
        workspaces: Option<Vec<String>>,
        managed: ManagedAuthPolicy,
    ) -> std::io::Result<bool> {
        self.update_login_restrictions(workspaces, Some(managed))
    }

    fn update_login_restrictions(
        &self,
        workspaces: Option<Vec<String>>,
        managed: Option<ManagedAuthPolicy>,
    ) -> std::io::Result<bool> {
        let mut restrictions = self.state.login_restrictions.write()
            .map_err(|_| std::io::Error::other("login restrictions lock is poisoned"))?;
        if restrictions.workspaces == workspaces
            && managed.as_ref().is_none_or(|managed| managed == &restrictions.managed)
        {
            return Ok(false);
        }
        let mut cached = self.state.inner.write()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        restrictions.workspaces = workspaces;
        if let Some(managed) = managed {
            restrictions.managed = managed;
        }
        Self::advance_load_retirement(&mut cached);
        cached.load_error = None;
        cached.auth = None;
        cached.permanent_refresh_failure = None;
        self.clear_managed_refresh_outcome();
        cached.policy_epoch += 1;
        cached.identity_epoch = cached.policy_epoch;
        self.state.auth_change_tx.send_modify(|revision| *revision += 1);
        Ok(true)
    }

    pub fn forced_chatgpt_workspace_id(&self) -> Option<Vec<String>> {
        self.state.login_restrictions
            .read()
            .ok()
            .and_then(|guard| guard.workspaces.clone())
    }

    pub fn effective_chatgpt_workspaces(&self) -> Option<Vec<String>> {
        let restrictions = self.state.login_restrictions.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        restrictions.managed.effective_chatgpt_workspaces(restrictions.workspaces.as_deref())
    }

    pub fn is_chatgpt_login_allowed(&self) -> bool {
        let restrictions = self.state.login_restrictions.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        restrictions.managed.allows_chatgpt_login(restrictions.workspaces.as_deref())
    }

    pub(super) fn chatgpt_login_restrictions(&self) -> (bool, Option<Vec<String>>) {
        let restrictions = self.state.login_restrictions.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let forced = restrictions.workspaces.as_deref();
        (
            restrictions.managed.allows_chatgpt_login(forced),
            restrictions.managed.effective_chatgpt_workspaces(forced),
        )
    }
}
