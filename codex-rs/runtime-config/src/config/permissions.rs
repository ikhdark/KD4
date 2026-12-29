//! Owns the built-in permission profiles with the names reserved for them.

use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_READ_ONLY;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_protocol::models::PermissionProfile;

const BUILT_IN_PERMISSION_PROFILES: [(&str, PermissionProfile); 3] = [
    (BUILT_IN_PERMISSION_PROFILE_READ_ONLY, PermissionProfile::Unsupported),
    (BUILT_IN_PERMISSION_PROFILE_WORKSPACE, PermissionProfile::Unsupported),
    (BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS, PermissionProfile::Disabled),
];

pub(super) fn builtin_permission_profiles()
-> impl Iterator<Item = (&'static str, PermissionProfile)> {
    BUILT_IN_PERMISSION_PROFILES.into_iter()
}

pub(super) fn builtin_permission_profile(profile_name: &str) -> Option<PermissionProfile> {
    builtin_permission_profiles().find_map(|(id, profile)| (id == profile_name).then_some(profile))
}
