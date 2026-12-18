//! Target-side permission overlays. Keep URI paths independent of the host filesystem.

use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::models::NetworkPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::permissions::escape_glob_literal_path;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use codex_utils_path_uri::PathUri;
use std::collections::HashSet;
use std::num::NonZeroUsize;

use super::access_covers;
use super::merge_file_system_permissions;
use super::merge_glob_scan_max_depth;
use super::merge_network_permissions;
use super::merge_permission_entries;

/// Normalizes a permission overlay without projecting its paths onto the host.
pub fn normalize_uri_additional_permissions(
    additional_permissions: UriAdditionalPermissionProfile,
) -> Result<UriAdditionalPermissionProfile, String> {
    let network = additional_permissions
        .network
        .filter(|network| !network.is_empty());
    let file_system = match additional_permissions.file_system {
        Some(file_system) => {
            let mut entries = Vec::with_capacity(file_system.entries.len());
            let mut seen = HashSet::new();
            for entry in file_system.entries {
                if matches!(&entry.path, FileSystemPath::GlobPattern { .. })
                    && entry.access != FileSystemAccessMode::Deny
                {
                    return Err(
                        "glob file system permissions only support deny-read entries".to_string(),
                    );
                }
                if seen.insert(entry.clone()) {
                    entries.push(entry);
                }
            }
            let file_system = FileSystemPermissions {
                entries,
                glob_scan_max_depth: file_system.glob_scan_max_depth,
            };
            (!file_system.is_empty()).then_some(file_system)
        }
        None => None,
    };
    Ok(UriAdditionalPermissionProfile {
        network,
        file_system,
    })
}

pub fn merge_uri_permission_profiles(
    base: Option<&UriAdditionalPermissionProfile>,
    permissions: Option<&UriAdditionalPermissionProfile>,
) -> Option<UriAdditionalPermissionProfile> {
    let Some(permissions) = permissions else {
        return base.cloned();
    };

    match base {
        Some(base) => Some(UriAdditionalPermissionProfile {
            network: merge_network_permissions(base.network.as_ref(), permissions.network.as_ref()),
            file_system: merge_file_system_permissions(
                base.file_system.as_ref(),
                permissions.file_system.as_ref(),
            ),
        })
        .filter(|permissions| !permissions.is_empty()),
        None => Some(permissions.clone()).filter(|permissions| !permissions.is_empty()),
    }
}

/// Restricts a URI grant to the paths and access modes that were requested.
pub fn intersect_uri_permission_profiles(
    requested: UriAdditionalPermissionProfile,
    granted: UriAdditionalPermissionProfile,
    cwd: &PathUri,
) -> UriAdditionalPermissionProfile {
    let file_system = requested
        .file_system
        .zip(granted.file_system.filter(|grant| !grant.entries.is_empty()))
        .and_then(|(requested_file_system, granted_file_system)| {
            let mut entries = Vec::new();
            let mut seen = HashSet::new();
            let requested_rules = requested_file_system.entries.iter().map(|entry| {
                let path = resolve_uri_permission_path(&entry.path, cwd);
                let depth = path.as_ref().map_or(0, |path| path.ancestors().count());
                (entry, path, depth)
            }).collect::<Vec<_>>();
            let mut write_paths = Vec::new();
            for rule in &granted_file_system.entries {
                let path = resolve_uri_permission_path(&rule.path, cwd);
                if !uri_grant_is_within_request(&requested_rules, rule, path.as_ref()) {
                    continue;
                }
                let entry = materialize_uri_cwd_dependent_entry(rule, cwd)?;
                if seen.insert(entry.clone()) {
                    if entry.access == FileSystemAccessMode::Write {
                        write_paths.extend(path);
                    }
                    entries.push(entry);
                }
            }
            if entries.is_empty() {
                return None;
            }
            for entry in requested_file_system
                .entries
                .iter()
                .chain(granted_file_system.entries.iter())
                .filter(|entry| entry.access == FileSystemAccessMode::Read)
            {
                let Some(read_path) = resolve_uri_permission_path(&entry.path, cwd) else {
                    continue;
                };
                if write_paths.iter().any(|write_path| {
                    &read_path != write_path && read_path.starts_with(write_path)
                }) {
                    let entry = materialize_uri_cwd_dependent_entry(entry, cwd)?;
                    if seen.insert(entry.clone()) {
                        entries.push(entry);
                    }
                }
            }
            // This target's aliases, symlinks and glob matches are not known on the
            // host. A lexical non-overlap is not enough to drop a deny from an
            // accepted grant. In the absence of any grant, do not add an overlay.
            for entry in requested_file_system
                .entries
                .iter()
                .chain(granted_file_system.entries.iter())
                .filter(|entry| entry.access == FileSystemAccessMode::Deny)
            {
                let entry = materialize_uri_cwd_dependent_entry(entry, cwd)?;
                if seen.insert(entry.clone()) {
                    entries.push(entry);
                }
            }
            Some(FileSystemPermissions {
                glob_scan_max_depth: merge_glob_scan_max_depth(
                    &requested_file_system.entries,
                    requested_file_system.glob_scan_max_depth.map(usize::from),
                    &granted_file_system.entries,
                    granted_file_system.glob_scan_max_depth.map(usize::from),
                )
                .and_then(NonZeroUsize::new),
                entries,
            })
        })
        .filter(|file_system| !file_system.is_empty());
    let network = match (requested.network, granted.network) {
        (
            Some(NetworkPermissions {
                enabled: Some(true),
            }),
            Some(NetworkPermissions {
                enabled: Some(true),
            }),
        ) => Some(NetworkPermissions {
            enabled: Some(true),
        }),
        _ => None,
    };
    UriAdditionalPermissionProfile {
        network,
        file_system,
    }
}

fn materialize_uri_cwd_dependent_entry(
    entry: &FileSystemSandboxEntry<PathUri>,
    cwd: &PathUri,
) -> Option<FileSystemSandboxEntry<PathUri>> {
    if matches!(
        &entry.path,
        FileSystemPath::Special {
            value: FileSystemSpecialPath::ProjectRoots { .. }
        }
    ) && let Some(path) = resolve_uri_permission_path(&entry.path, cwd)
    {
        return Some(FileSystemSandboxEntry {
            path: FileSystemPath::Path { path },
            access: entry.access,
        });
    }
    if let FileSystemPath::GlobPattern { pattern } = &entry.path {
        // Resolve using the target's convention, never the host filesystem.
        let literal_cwd = cwd.join(&escape_glob_literal_path(&cwd.inferred_native_path_string())).ok()?;
        let path = literal_cwd.join(pattern).ok()?;
        return Some(FileSystemSandboxEntry {
            path: FileSystemPath::GlobPattern {
                pattern: path.inferred_native_path_string(),
            },
            access: entry.access,
        });
    }
    Some(entry.clone())
}

fn uri_grant_is_within_request(
    requested: &[(&FileSystemSandboxEntry<PathUri>, Option<PathUri>, usize)],
    granted: &FileSystemSandboxEntry<PathUri>,
    granted_path: Option<&PathUri>,
) -> bool {
    if !granted.access.can_read() {
        return false;
    }
    let Some(granted_path) = granted_path else {
        return requested.iter().any(|(entry, _, _)| {
            entry.path == granted.path && access_covers(entry.access, granted.access)
        });
    };
    if requested.iter().any(|(entry, path, _)| {
        entry.access == FileSystemAccessMode::Deny
            && path.as_ref().map_or_else(
                || matches!(&entry.path, FileSystemPath::GlobPattern { .. }),
                |path| granted_path.starts_with(path),
            )
    }) {
        return false;
    }
    // The nearest covering path wins; preserve equal-depth access precedence.
    requested.iter()
        .filter_map(|(entry, path, depth)| {
            let path = path.as_ref()?;
            granted_path.starts_with(path).then_some((*depth, entry.access))
        })
        .max()
        .is_some_and(|(_, access)| access_covers(access, granted.access))
}

fn resolve_uri_permission_path(path: &FileSystemPath<PathUri>, cwd: &PathUri) -> Option<PathUri> {
    match path {
        FileSystemPath::Path { path } => Some(path.clone()),
        FileSystemPath::GlobPattern { .. } => None,
        FileSystemPath::Special { value } => match value {
            FileSystemSpecialPath::Root => {
                let mut root = cwd.clone();
                while let Some(parent) = root.parent() {
                    root = parent;
                }
                Some(root)
            }
            FileSystemSpecialPath::ProjectRoots { subpath } => match subpath {
                Some(subpath) => subpath.to_str().and_then(|subpath| cwd.join(subpath).ok()),
                None => Some(cwd.clone()),
            },
            FileSystemSpecialPath::Tmpdir
            | FileSystemSpecialPath::Minimal
            | FileSystemSpecialPath::Unknown { .. } => None,
        },
    }
}

pub fn effective_permission_profile_uri(
    permission_profile: &PermissionProfile,
    additional_permissions: Option<&UriAdditionalPermissionProfile>,
) -> PermissionProfile<PathUri> {
    let mut effective: PermissionProfile<PathUri> = permission_profile.clone().into();
    let Some(additional_permissions) = additional_permissions else {
        return effective;
    };
    let network_enabled = additional_permissions
        .network
        .as_ref()
        .and_then(|network| network.enabled)
        .unwrap_or(false);
    match &mut effective {
        PermissionProfile::Managed {
            file_system,
            network,
        } => {
            if network_enabled {
                *network = NetworkSandboxPolicy::Enabled;
            }
            if let (
                ManagedFileSystemPermissions::Restricted {
                    entries,
                    glob_scan_max_depth,
                },
                Some(additional_file_system),
            ) = (file_system, additional_permissions.file_system.as_ref())
            {
                let base_depth = *glob_scan_max_depth;
                *glob_scan_max_depth = merge_glob_scan_max_depth(
                    entries,
                    base_depth.map(usize::from),
                    &additional_file_system.entries,
                    additional_file_system.glob_scan_max_depth.map(usize::from),
                )
                .and_then(NonZeroUsize::new);
                *entries = merge_permission_entries(entries, &additional_file_system.entries);
            }
        }
        PermissionProfile::External { network } => {
            if network_enabled {
                *network = NetworkSandboxPolicy::Enabled;
            }
        }
        PermissionProfile::Disabled => {}
    }
    effective
}
