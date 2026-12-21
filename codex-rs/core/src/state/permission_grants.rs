use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use codex_sandboxing::policy_transforms::merge_uri_permission_profiles;
use std::collections::HashMap;

/// Each session and each turn owns its own grants. Only the per-scope merge
/// and lookup are shared, never the lifetime or the authority to grant.
#[derive(Default)]
pub(super) struct PermissionGrants {
    by_approval_scope_id: HashMap<String, UriAdditionalPermissionProfile>,
}

impl PermissionGrants {
    pub(super) fn record(
        &mut self,
        approval_scope_id: &str,
        permissions: &UriAdditionalPermissionProfile,
    ) {
        if let Some(granted) = merge_uri_permission_profiles(
            self.by_approval_scope_id.get(approval_scope_id),
            Some(permissions),
        ) {
            self.by_approval_scope_id
                .insert(approval_scope_id.to_owned(), granted);
        }
    }

    pub(super) fn get(&self, approval_scope_id: &str) -> Option<UriAdditionalPermissionProfile> {
        self.by_approval_scope_id.get(approval_scope_id).cloned()
    }
}
