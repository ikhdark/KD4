//! Compiling a selected permission profile into a runtime policy.

mod builtin_profiles;
mod filesystem_rules;

use std::io;
use std::path::Path;

use codex_config::permissions_toml::NetworkToml;
use codex_config::permissions_toml::PermissionProfileToml;
use codex_config::permissions_toml::PermissionsToml;
use codex_config::permissions_toml::WorkspaceRootsToml;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
pub(crate) use builtin_profiles::BUILT_IN_DANGER_FULL_ACCESS_PROFILE;
pub(crate) use builtin_profiles::BuiltInPermissionProfileId;
pub(crate) use builtin_profiles::is_builtin_permission_profile_name;
pub(crate) use builtin_profiles::reject_unknown_builtin_permission_profile;
pub(crate) use builtin_profiles::validate_user_permission_profile_names;
pub(super) use builtin_profiles::builtin_permission_profiles;
use builtin_profiles::builtin_permission_profile;
use builtin_profiles::extensible_builtin_parent_profile;
use filesystem_rules::unsupported_read_write_glob_paths;
use filesystem_rules::visit_filesystem_permissions;

pub(crate) fn resolve_permission_profile(
    permissions: &PermissionsToml,
    profile_name: &str,
) -> io::Result<PermissionProfileToml> {
    permissions
        .resolve_profile(profile_name, extensible_builtin_parent_profile)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))
}

fn compile_resolved_permission_profile(
    profile: &PermissionProfileToml,
    profile_name: &str,
    startup_warnings: &mut Vec<String>,
) -> io::Result<(FileSystemSandboxPolicy, NetworkSandboxPolicy)> {
    let mut file_system = FileSystemSandboxPolicy::restricted(Vec::new());
    match profile
        .filesystem
        .as_ref()
        .filter(|filesystem| !filesystem.is_empty())
    {
        None => startup_warnings.push(missing_filesystem_entries_warning(profile_name)),
        Some(filesystem) => {
            for pattern in unsupported_read_write_glob_paths(filesystem) {
                startup_warnings.push(format!(
                    "Filesystem glob `{pattern}` uses `read` or `write` access, which is not fully supported by this platform's sandboxing. Use an exact path or trailing `/**` subtree rule instead. `deny` globs are supported."
                ));
            }
        }
    }
    file_system.glob_scan_max_depth = visit_filesystem_permissions(
        profile.filesystem.as_ref(),
        Some(&mut file_system.entries),
        Some(startup_warnings),
    )?;
    let network =
        compile_network_sandbox_policy(profile.network.as_ref(), NetworkSandboxPolicy::Restricted);
    Ok((file_system, network))
}

pub(crate) fn compile_permission_profile_selection(
    permissions: Option<&PermissionsToml>,
    profile_name: &str,
    policy_cwd: &Path,
    startup_warnings: &mut Vec<String>,
) -> io::Result<(PermissionProfile, Vec<AbsolutePathBuf>)> {
    if let Some(permission_profile) = builtin_permission_profile(profile_name) {
        return Ok((permission_profile, Vec::new()));
    }
    reject_unknown_builtin_permission_profile(profile_name)?;

    let permissions = permissions.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "default_permissions requires a `[permissions]` table",
        )
    })?;
    let profile = resolve_permission_profile(permissions, profile_name)?;
    let (file_system, network) =
        compile_resolved_permission_profile(&profile, profile_name, startup_warnings)?;
    let workspace_roots = compile_workspace_roots(profile.workspace_roots.as_ref(), policy_cwd);
    let file_system =
        file_system.with_materialized_project_roots_for_workspace_roots(&workspace_roots);
    let permission_profile = PermissionProfile::from_runtime_permissions(&file_system, network);
    Ok((permission_profile, workspace_roots))
}

fn compile_workspace_roots(
    workspace_roots: Option<&WorkspaceRootsToml>,
    policy_cwd: &Path,
) -> Vec<AbsolutePathBuf> {
    workspace_roots.map_or_else(Vec::new, |workspace_roots| {
        workspace_roots
            .enabled_roots()
            .map(|path| AbsolutePathBuf::resolve_path_against_base(path, policy_cwd))
            .collect()
    })
}

fn compile_network_sandbox_policy(
    network: Option<&NetworkToml>,
    base_network_sandbox_policy: NetworkSandboxPolicy,
) -> NetworkSandboxPolicy {
    let Some(network) = network else {
        return base_network_sandbox_policy;
    };

    match network.enabled {
        Some(true) => NetworkSandboxPolicy::Enabled,
        Some(false) => NetworkSandboxPolicy::Restricted,
        None => base_network_sandbox_policy,
    }
}

fn missing_filesystem_entries_warning(profile_name: &str) -> String {
    format!(
        "Permissions profile `{profile_name}` does not define any recognized filesystem entries for this version of Codex. This legacy profile describes restricted filesystem access. Upgrade Codex if this profile expects filesystem permissions."
    )
}
