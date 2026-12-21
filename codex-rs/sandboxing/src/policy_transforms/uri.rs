//! Target-side permission overlays. Keep URI paths independent of the host filesystem.

use codex_protocol::models::ManagedFileSystemPermissions;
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
use super::finish_file_system_grant;
use super::grants_network_access;
use super::intersect_network_permissions;
use super::merge_file_system_permissions;
use super::merge_glob_scan_max_depth;
use super::merge_network_permissions;
use super::merge_permission_entries;
use super::normalize_file_system_permissions;

/// Normalizes a permission overlay without projecting its paths onto the host.
pub fn normalize_uri_additional_permissions(
    additional_permissions: UriAdditionalPermissionProfile,
) -> Result<UriAdditionalPermissionProfile, String> {
    let network = additional_permissions
        .network
        .filter(|network| !network.is_empty());
    let file_system = normalize_file_system_permissions(additional_permissions.file_system, Some)?;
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
            finish_file_system_grant(
                &requested_file_system,
                &granted_file_system,
                entries,
                seen,
                |path| {
                    resolve_uri_permission_path(path, cwd).is_some_and(|read_path| {
                        write_paths.iter().any(|write_path| {
                            &read_path != write_path && read_path.starts_with(write_path)
                        })
                    })
                },
                |entry| materialize_uri_cwd_dependent_entry(entry, cwd),
            )
        });
    let network =
        intersect_network_permissions(requested.network.as_ref(), granted.network.as_ref());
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
    let network_enabled = grants_network_access(additional_permissions.network.as_ref());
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
