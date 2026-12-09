use codex_protocol::error::CodexErr;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::SandboxPolicy;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;

#[derive(Debug)]
pub struct SandboxCommand {
    pub program: OsString,
    pub args: Vec<String>,
    pub cwd: PathUri,
    pub env: HashMap<String, String>,
}

/// An unrestricted launch request retaining URI inputs for the execution boundary.
/// Build this only at the execution boundary: in exec-server, or in its logical equivalent within
/// app-server. Orchestration and transport code should retain [`PathUri`] values and defer
/// conversion to native paths until this request is created.
#[derive(Debug)]
pub struct SandboxExecRequest {
    pub command: Vec<String>,
    pub cwd: PathUri,
    pub env: HashMap<String, String>,
    pub permission_profile: PermissionProfile,
}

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
