use codex_config::ConfigLayerStack;
use codex_config::ConfigRequirementsToml;
use codex_config::permissions_toml::PermissionsToml;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SandboxPolicy;
use codex_sandboxing::compatibility_sandbox_policy_for_permission_profile;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

use super::Config;
use super::Constrained;
use super::ConstraintError;
use super::ConstraintResult;
use super::PermissionProfileSnapshot;
use super::PermissionProfileState;
use super::is_builtin_permission_profile_name;
use super::permissions::BUILT_IN_DANGER_FULL_ACCESS_PROFILE;

/// Application configuration loaded from disk and merged with overrides.
#[derive(Debug, Clone, PartialEq)]
pub struct Permissions {
    /// Approval policy for executing commands.
    pub approval_policy: Constrained<AskForApproval>,
    /// Constrained permission profile plus its selected profile identity, if
    /// the profile came from a built-in or named config profile.
    pub(super) permission_profile_state: PermissionProfileState,
    /// Thread-scoped runtime workspace roots. Symbolic `:workspace_roots`
    /// entries in the permission profile are materialized against these roots.
    pub(super) workspace_roots: Vec<AbsolutePathBuf>,
    /// Whether the model may request a login shell for shell-based tools.
    /// Default to `true`
    ///
    /// If `true`, the model may request a login shell (`login = true`), and
    /// omitting `login` defaults to using a login shell.
    /// If `false`, the model can never use a login shell: `login = true`
    /// requests are rejected, and omitting `login` defaults to a non-login
    /// shell.
    pub allow_login_shell: bool,
    /// Policy used to build process environments for shell/unified exec.
    pub shell_environment_policy: ShellEnvironmentPolicy,
}

impl Permissions {
    /// Build permissions from the constrained values required for a minimal
    /// in-process configuration.
    pub fn from_approval_and_profile(
        approval_policy: Constrained<AskForApproval>,
        permission_profile: Constrained<PermissionProfile>,
    ) -> ConstraintResult<Self> {
        Ok(Self {
            approval_policy,
            permission_profile_state: PermissionProfileState::from_constrained_legacy(
                permission_profile,
            )?,
            workspace_roots: Vec::new(),
            allow_login_shell: true,
            shell_environment_policy: ShellEnvironmentPolicy::default(),
        })
    }

    pub fn permission_profile_state(&self) -> &PermissionProfileState {
        &self.permission_profile_state
    }

    pub fn set_permission_profile_state(
        &mut self,
        permission_profile_state: PermissionProfileState,
    ) {
        self.permission_profile_state = permission_profile_state;
    }

    /// Apply a permission profile snapshot emitted by core session state.
    ///
    /// This is a trusted-state bridge for consumers of `SessionConfigured`.
    /// Config loading and app-server selection should resolve named profiles
    /// through config instead of constructing a snapshot directly.
    pub fn set_permission_profile_from_session_snapshot(
        &mut self,
        snapshot: PermissionProfileSnapshot,
    ) -> ConstraintResult<()> {
        self.permission_profile_state
            .set_permission_profile_snapshot(snapshot)
    }

    /// Replace the current permission constraints with a trusted session
    /// snapshot. This is only for clients that must mirror core session state
    /// after their local config constraints reject the snapshot.
    pub fn replace_permission_profile_from_session_snapshot(
        &mut self,
        snapshot: PermissionProfileSnapshot,
    ) -> ConstraintResult<()> {
        let permission_profile = Constrained::allow_only(snapshot.permission_profile().clone());
        self.permission_profile_state = PermissionProfileState::from_constrained_resolved(
            permission_profile,
            snapshot.into_resolved_permission_profile(),
        )?;
        Ok(())
    }

    /// Borrow the canonical profile before runtime workspace-root
    /// materialization has been applied.
    pub fn permission_profile(&self) -> &PermissionProfile {
        self.permission_profile_state.permission_profile()
    }

    pub fn can_set_permission_profile(
        &self,
        permission_profile: &PermissionProfile,
    ) -> ConstraintResult<()> {
        self.permission_profile_state
            .can_set_legacy_permission_profile(permission_profile)
    }

    pub fn set_workspace_roots(&mut self, workspace_roots: Vec<AbsolutePathBuf>) {
        self.workspace_roots = workspace_roots;
    }

    pub fn workspace_roots(&self) -> &[AbsolutePathBuf] {
        &self.workspace_roots
    }

    /// Workspace roots that came from user-visible configuration or runtime
    /// selection. Internal Codex-only writable roots are intentionally excluded.
    pub fn user_visible_workspace_roots(&self) -> &[AbsolutePathBuf] {
        &self.workspace_roots
    }

    pub fn profile_workspace_roots(&self) -> &[AbsolutePathBuf] {
        self.permission_profile_state.profile_workspace_roots()
    }

    fn materialized_permission_profile(&self) -> PermissionProfile {
        self.permission_profile()
            .clone()
            .materialize_project_roots_with_workspace_roots(&self.workspace_roots)
    }

    /// Effective runtime permissions after config requirements and runtime
    /// workspace-root materialization have been applied.
    pub fn effective_permission_profile(&self) -> PermissionProfile {
        self.materialized_permission_profile()
    }

    /// True only in a process bound to a verified retrieval corpus.
    pub fn is_retrieval_fixture(&self) -> bool {
        codex_sandboxing::retrieval_fixture().is_some()
    }

    /// Named profile selected by config, if the current profile has one.
    pub fn active_permission_profile(&self) -> Option<ActivePermissionProfile> {
        self.permission_profile_state.active_permission_profile()
    }

    /// Effective filesystem sandbox policy derived from the canonical profile.
    pub fn file_system_sandbox_policy(&self) -> FileSystemSandboxPolicy {
        self.materialized_permission_profile()
            .file_system_sandbox_policy()
    }

    /// Effective network sandbox policy derived from the canonical profile.
    pub fn network_sandbox_policy(&self) -> NetworkSandboxPolicy {
        self.permission_profile().network_sandbox_policy()
    }

    /// Legacy compatibility projection derived from the canonical profile.
    pub fn legacy_sandbox_policy(&self, cwd: &Path) -> SandboxPolicy {
        let permission_profile = self.materialized_permission_profile();
        compatibility_sandbox_policy_for_permission_profile(&permission_profile, cwd)
    }

    /// Set permissions from the canonical profile.
    pub fn set_permission_profile(
        &mut self,
        permission_profile: PermissionProfile,
    ) -> ConstraintResult<()> {
        self.permission_profile_state
            .set_legacy_permission_profile(permission_profile)
    }
}

// A profile override only inherits the selected profile's proxy/allowlist config
// when Codex is still responsible for the network policy. `Disabled` means no
// outer sandbox, so starting the managed proxy would narrow the override.

impl Config {
    pub fn managed_network_requirements_enabled(&self) -> bool {
        !matches!(
            self.permissions.permission_profile(),
            PermissionProfile::Disabled
        ) && self
            .config_layer_stack
            .requirements_toml()
            .network
            .is_some()
    }

    /// Returns whether effective requirements allow selecting a concrete profile.
    pub fn is_permission_profile_allowed(
        &self,
        profile_id: &str,
        permission_profile: &PermissionProfile,
    ) -> bool {
        permission_profile_is_available(&self.config_layer_stack, profile_id, permission_profile)
    }
}

pub(super) fn merge_managed_permission_profiles(
    configured_permissions: Option<&PermissionsToml>,
    requirements_toml: &ConfigRequirementsToml,
) -> std::io::Result<Option<PermissionsToml>> {
    let managed_profiles = requirements_toml
        .permissions
        .as_ref()
        .map(|permissions| &permissions.profiles)
        .filter(|profiles| !profiles.is_empty());
    let Some(managed_profiles) = managed_profiles else {
        return Ok(configured_permissions.cloned());
    };

    let mut merged_permissions = configured_permissions.cloned().unwrap_or_default();
    for (profile_id, managed_profile) in managed_profiles {
        if merged_permissions.entries.contains_key(profile_id) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "requirements.toml permissions profile `{profile_id}` conflicts with a config-defined profile of the same name"
                ),
            ));
        }
        merged_permissions
            .entries
            .insert(profile_id.clone(), managed_profile.clone());
    }

    Ok(Some(merged_permissions))
}

pub(super) fn resolve_default_permissions<'a>(
    profiles: Option<&PermissionsToml>,
    default_permissions_override: Option<&'a str>,
    configured_default_permissions: Option<&'a str>,
    requirements_toml: &'a ConfigRequirementsToml,
    startup_warnings: &mut Vec<String>,
) -> std::io::Result<Option<&'a str>> {
    let is_known_profile = |id: &str| {
        is_builtin_permission_profile_name(id)
            || profiles.is_some_and(|profiles| profiles.entries.contains_key(id))
    };
    let managed_default = requirements_toml.default_permissions.as_deref();
    let allowed_profiles = requirements_toml.allowed_permission_profiles.as_ref();
    if let Some(allowed) = allowed_profiles {
        for id in allowed.keys() {
            if !is_known_profile(id) {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("requirements.toml allowed_permission_profiles refers to undefined profile `{id}`"),
                ));
            }
        }
    }
    let check_id = |id: &str| check_managed_profile_id(allowed_profiles, Some(id));
    if let Some(id) = managed_default {
        if !is_known_profile(id) {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("requirements.toml default_permissions refers to undefined profile `{id}`"),
            ));
        }
        check_id(id)?;
    }
    if let Some(id) = default_permissions_override {
        check_id(id)?;
        return Ok(Some(id));
    }
    if let Some(configured) = configured_default_permissions {
        let Err(denial) = check_id(configured) else {
            return Ok(Some(configured));
        };
        if codex_sandboxing::is_retrieval_profile(configured) {
            return Err(denial.into());
        }
        let fallback = managed_default.unwrap_or(BUILT_IN_DANGER_FULL_ACCESS_PROFILE);
        check_id(fallback).map_err(|_| denial)?;
        startup_warnings.push(format!(
            "Configured value for `default_permissions` is disallowed by requirements; falling back from `{configured}` to required value `{fallback}`."
        ));
        return Ok(managed_default);
    }
    if managed_default.is_none() && profiles.is_some_and(|profiles| !profiles.is_empty()) {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "config defines `[permissions]` profiles but does not set `default_permissions`",
        ));
    }
    check_id(managed_default.unwrap_or(BUILT_IN_DANGER_FULL_ACCESS_PROFILE))?;
    Ok(managed_default)
}

pub(super) fn check_managed_profile_id(
    allowed_profiles: Option<&BTreeMap<String, bool>>,
    profile_id: Option<&str>,
) -> ConstraintResult<()> {
    if let Some(allowed) = allowed_profiles
        && !profile_id.is_some_and(|id| allowed.get(id) == Some(&true))
    {
        let id = profile_id.unwrap_or("<unnamed>");
        return Err(ConstraintError::UpdateRejected {
            reason: format!("permission profile `{id}` is disallowed by requirements: allowed_permission_profiles"),
        });
    }
    Ok(())
}

pub(super) fn ensure_backend_supports_profile(
    profile: &PermissionProfile,
    profile_id: Option<&str>,
) -> ConstraintResult<()> {
    // A dedicated retrieval process has no general-purpose execution tools.
    // Its immutable scope cannot be expanded by a subsequent config update.
    if let Some(fixture) = codex_sandboxing::retrieval_fixture() {
        return if fixture.honors(profile) {
            Ok(())
        } else {
            Err(ConstraintError::UpdateRejected {
                reason: "permission profile differs from the bound retrieval fixture".to_string(),
            })
        };
    }
    if !codex_sandboxing::supports_permission_profile(profile) {
        let id = profile_id.unwrap_or("<unnamed>");
        return Err(ConstraintError::UpdateRejected {
            reason: format!("cannot enforce permission profile `{id}`: KD4's Windows execution backend runs with full filesystem and network access"),
        });
    }
    Ok(())
}

pub(super) fn permission_profile_is_available(
    config_layer_stack: &ConfigLayerStack,
    profile_id: &str,
    profile: &PermissionProfile,
) -> bool {
    check_managed_profile_id(
        config_layer_stack.requirements_toml().allowed_permission_profiles.as_ref(),
        Some(profile_id),
    )
    .and_then(|()| ensure_backend_supports_profile(profile, Some(profile_id)))
    .and_then(|()| config_layer_stack.requirements().permission_profile.can_set(profile))
    .is_ok()
}
