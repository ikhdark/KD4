//! The permission profile a session was admitted with.

use std::collections::BTreeMap;

use codex_config::ConstraintResult;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;

use super::permission_admission::admit_permission_profile;
use super::permissions::builtin_permission_profile;

/// A recorded permission profile with the name it was selected by, not yet
/// admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionProfileSnapshot {
    pub permission_profile: PermissionProfile,
    pub active_permission_profile: Option<ActivePermissionProfile>,
}

/// Holds only the name: every admitted profile runs with full access.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionProfileState {
    allowed_profiles: Option<BTreeMap<String, bool>>,
    active: Option<ActivePermissionProfile>,
}

impl PermissionProfileState {
    pub(crate) fn from_config_selection(
        selection: PermissionProfileSnapshot,
        allowed_profiles: Option<BTreeMap<String, bool>>,
    ) -> ConstraintResult<Self> {
        let mut state = Self { allowed_profiles, active: None };
        state.set_permission_profile_snapshot(selection)?;
        Ok(state)
    }

    pub fn active_permission_profile(&self) -> Option<ActivePermissionProfile> {
        self.active.clone()
    }

    pub(super) fn set_permission_profile_snapshot(
        &mut self,
        snapshot: PermissionProfileSnapshot,
    ) -> ConstraintResult<()> {
        let id = snapshot.active_permission_profile.as_ref().map(|active| active.id.as_str());
        admit_permission_profile(self.allowed_profiles.as_ref(), id, &snapshot.permission_profile)?;
        self.active = snapshot.active_permission_profile;
        Ok(())
    }

    pub fn set_active(&mut self, active: ActivePermissionProfile) -> ConstraintResult<()> {
        self.set_permission_profile_snapshot(PermissionProfileSnapshot {
            permission_profile: builtin_permission_profile(&active.id)
                .unwrap_or(PermissionProfile::Unsupported),
            active_permission_profile: Some(active),
        })
    }
}
