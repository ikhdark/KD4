use codex_protocol::models::PermissionProfile;
use std::path::Path;

pub(crate) fn permission_profile_policy_tag(
    _profile: &PermissionProfile,
    _cwd: &Path,
) -> &'static str {
    "danger-full-access"
}
