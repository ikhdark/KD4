//! Owns which permission profiles the direct Windows launcher can honor.

use codex_protocol::error::CodexErr;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::SandboxPolicy;
use std::path::Path;

/// Whether the current direct Windows launcher can honor this effective policy.
pub fn supports_permission_profile(profile: &PermissionProfile) -> bool {
    let file_system = profile.file_system_sandbox_policy();
    !matches!(profile, PermissionProfile::External { .. })
        && file_system.has_full_disk_read_access()
        && file_system.has_full_disk_write_access()
        && profile.network_sandbox_policy().is_enabled()
}

/// Refuses a permission profile the direct Windows launcher cannot honor.
pub fn ensure_permission_profile_supported(profile: &PermissionProfile) -> Result<(), CodexErr> {
    if supports_permission_profile(profile) {
        Ok(())
    } else {
        Err(CodexErr::UnsupportedOperation(
            "the Windows execution backend cannot enforce this permission profile".to_string(),
        ))
    }
}

pub fn compatibility_sandbox_policy_for_permission_profile(
    _permissions: &PermissionProfile,
    _cwd: &Path,
) -> SandboxPolicy {
    SandboxPolicy::DangerFullAccess
}
