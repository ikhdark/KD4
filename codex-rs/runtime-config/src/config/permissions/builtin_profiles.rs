//! Owns the built-in permission profiles with the names reserved for them.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use codex_config::permissions_toml::FilesystemPermissionToml;
use codex_config::permissions_toml::FilesystemPermissionsToml;
use codex_config::permissions_toml::PermissionProfileToml;
use codex_config::permissions_toml::PermissionsToml;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_READ_ONLY;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSpecialPath;

use super::filesystem_rules::MINIMAL_PATH_NAME;
use super::filesystem_rules::ROOT_PATH_NAME;
use super::filesystem_rules::TMPDIR_PATH_NAME;
use super::filesystem_rules::WORKSPACE_ROOTS_PATH_NAME;

pub(crate) const BUILT_IN_READ_ONLY_PROFILE: &str = BUILT_IN_PERMISSION_PROFILE_READ_ONLY;

pub(crate) const BUILT_IN_WORKSPACE_PROFILE: &str = BUILT_IN_PERMISSION_PROFILE_WORKSPACE;

pub(crate) const BUILT_IN_DANGER_FULL_ACCESS_PROFILE: &str =
    BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuiltInPermissionProfileId {
    ReadOnly,
    Workspace,
    DangerFullAccess,
}

#[derive(Clone, Copy)]
struct BuiltInPermissionProfileDescriptor {
    id: &'static str,
    kind: BuiltInPermissionProfileId,
}

const BUILT_IN_PERMISSION_PROFILES: [BuiltInPermissionProfileDescriptor; 3] = [
    BuiltInPermissionProfileDescriptor {
        id: BUILT_IN_READ_ONLY_PROFILE,
        kind: BuiltInPermissionProfileId::ReadOnly,
    },
    BuiltInPermissionProfileDescriptor {
        id: BUILT_IN_WORKSPACE_PROFILE,
        kind: BuiltInPermissionProfileId::Workspace,
    },
    BuiltInPermissionProfileDescriptor {
        id: BUILT_IN_DANGER_FULL_ACCESS_PROFILE,
        kind: BuiltInPermissionProfileId::DangerFullAccess,
    },
];

fn builtin_permission_profile_descriptor(
    profile_name: &str,
) -> Option<BuiltInPermissionProfileDescriptor> {
    BUILT_IN_PERMISSION_PROFILES
        .iter()
        .copied()
        .find(|descriptor| descriptor.id == profile_name)
}

impl BuiltInPermissionProfileId {
    pub(crate) fn from_str(id: &str) -> Option<Self> {
        builtin_permission_profile_descriptor(id).map(|descriptor| descriptor.kind)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => BUILT_IN_READ_ONLY_PROFILE,
            Self::Workspace => BUILT_IN_WORKSPACE_PROFILE,
            Self::DangerFullAccess => BUILT_IN_DANGER_FULL_ACCESS_PROFILE,
        }
    }
}

pub(in crate::config) fn builtin_permission_profiles()
-> impl Iterator<Item = (&'static str, PermissionProfile)> {
    BUILT_IN_PERMISSION_PROFILES.into_iter().map(|descriptor| {
        (
            descriptor.id,
            descriptor.permission_profile(),
        )
    })
}

impl BuiltInPermissionProfileDescriptor {
    pub(super) fn permission_profile(self) -> PermissionProfile {
        match self.kind {
            BuiltInPermissionProfileId::ReadOnly => PermissionProfile::read_only(),
            BuiltInPermissionProfileId::Workspace => PermissionProfile::workspace_write(),
            BuiltInPermissionProfileId::DangerFullAccess => PermissionProfile::Disabled,
        }
    }

    fn extensible_parent_profile(self) -> Option<PermissionProfileToml> {
        let file_system = match self.kind {
            BuiltInPermissionProfileId::ReadOnly => FileSystemSandboxPolicy::read_only(),
            BuiltInPermissionProfileId::Workspace => FileSystemSandboxPolicy::workspace_write(
                &[],
                /*exclude_tmpdir_env_var*/ false,
            ),
            BuiltInPermissionProfileId::DangerFullAccess => return None,
        };
        Some(permission_profile_toml_from_file_system_policy(file_system))
    }
}

pub(crate) fn is_builtin_permission_profile_name(profile_name: &str) -> bool {
    builtin_permission_profile_descriptor(profile_name).is_some()
}

pub(super) fn builtin_permission_profile(profile_name: &str) -> Option<PermissionProfile> {
    builtin_permission_profile_descriptor(profile_name)
        .map(BuiltInPermissionProfileDescriptor::permission_profile)
}

pub(crate) fn validate_user_permission_profile_names(
    permissions: Option<&PermissionsToml>,
) -> io::Result<()> {
    let Some(permissions) = permissions else {
        return Ok(());
    };

    for profile_name in permissions.entries.keys() {
        if profile_name.starts_with(':') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "permissions profile `{profile_name}` uses a reserved built-in profile prefix"
                ),
            ));
        }
    }

    Ok(())
}

pub(super) fn extensible_builtin_parent_profile(profile_name: &str) -> Option<PermissionProfileToml> {
    builtin_permission_profile_descriptor(profile_name)
        .and_then(BuiltInPermissionProfileDescriptor::extensible_parent_profile)
}

fn permission_profile_toml_from_file_system_policy(
    file_system: FileSystemSandboxPolicy,
) -> PermissionProfileToml {
    let mut filesystem = FilesystemPermissionsToml {
        glob_scan_max_depth: file_system.glob_scan_max_depth,
        entries: BTreeMap::new(),
    };
    for entry in file_system.entries {
        insert_filesystem_permission_toml(&mut filesystem.entries, entry);
    }
    PermissionProfileToml {
        description: None,
        extends: None,
        workspace_roots: None,
        filesystem: Some(filesystem),
        network: None,
    }
}

fn insert_filesystem_permission_toml(
    entries: &mut BTreeMap<String, FilesystemPermissionToml>,
    entry: FileSystemSandboxEntry,
) {
    match entry.path {
        FileSystemPath::Path { path } => {
            entries.insert(
                path.into_path_buf().to_string_lossy().into_owned(),
                FilesystemPermissionToml::Access(entry.access),
            );
        }
        FileSystemPath::GlobPattern { pattern } => {
            entries.insert(pattern, FilesystemPermissionToml::Access(entry.access));
        }
        FileSystemPath::Special { value } => {
            insert_special_filesystem_permission_toml(entries, value, entry.access);
        }
    }
}

fn insert_special_filesystem_permission_toml(
    entries: &mut BTreeMap<String, FilesystemPermissionToml>,
    value: FileSystemSpecialPath,
    access: FileSystemAccessMode,
) {
    match value {
        FileSystemSpecialPath::Root => {
            entries.insert(
                ROOT_PATH_NAME.to_string(),
                FilesystemPermissionToml::Access(access),
            );
        }
        FileSystemSpecialPath::Minimal => {
            entries.insert(
                MINIMAL_PATH_NAME.to_string(),
                FilesystemPermissionToml::Access(access),
            );
        }
        FileSystemSpecialPath::ProjectRoots { subpath } => {
            insert_scoped_filesystem_permission_toml(
                entries,
                WORKSPACE_ROOTS_PATH_NAME.to_string(),
                subpath.unwrap_or_else(|| PathBuf::from(".")),
                access,
            );
        }
        FileSystemSpecialPath::Tmpdir => {
            entries.insert(
                TMPDIR_PATH_NAME.to_string(),
                FilesystemPermissionToml::Access(access),
            );
        }
        FileSystemSpecialPath::Unknown { path, subpath } => {
            if let Some(subpath) = subpath {
                insert_scoped_filesystem_permission_toml(entries, path, subpath, access);
            } else {
                entries.insert(path, FilesystemPermissionToml::Access(access));
            }
        }
    };
}

fn insert_scoped_filesystem_permission_toml(
    entries: &mut BTreeMap<String, FilesystemPermissionToml>,
    path: String,
    subpath: PathBuf,
    access: FileSystemAccessMode,
) {
    let permission = entries
        .entry(path)
        .or_insert_with(|| FilesystemPermissionToml::Scoped(BTreeMap::new()));
    match permission {
        FilesystemPermissionToml::Scoped(scoped_entries) => {
            scoped_entries.insert(subpath.to_string_lossy().into_owned(), access);
        }
        FilesystemPermissionToml::Access(_) => {
            *permission = FilesystemPermissionToml::Scoped(BTreeMap::from([(
                subpath.to_string_lossy().into_owned(),
                access,
            )]));
        }
    }
}

pub(crate) fn reject_unknown_builtin_permission_profile(profile_name: &str) -> io::Result<()> {
    if profile_name.starts_with(':') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("default_permissions refers to unknown built-in profile `{profile_name}`"),
        ));
    }

    Ok(())
}
