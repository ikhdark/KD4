use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::NetworkPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxKind;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::permissions::PreparedFileSystemAccess;
use codex_protocol::permissions::ReadDenyMatcher;
use codex_protocol::permissions::escape_glob_literal_path;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::canonicalize_preserving_symlinks;
use std::collections::HashSet;
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;

mod uri;

pub use uri::effective_permission_profile_uri;
pub use uri::intersect_uri_permission_profiles;
pub use uri::merge_uri_permission_profiles;
pub use uri::normalize_uri_additional_permissions;

pub fn normalize_additional_permissions(
    additional_permissions: AdditionalPermissionProfile,
) -> Result<AdditionalPermissionProfile, String> {
    let network = additional_permissions
        .network
        .filter(|network| !network.is_empty());
    let mut seen_native = HashSet::new();
    let file_system =
        normalize_file_system_permissions(additional_permissions.file_system, |mut entry| {
            if let FileSystemPath::Path { path } = &mut entry.path {
                // Resolve one spelling at most once during this normalization.
                // Different spellings can still produce the same normalized entry.
                let key = (path.as_path().as_os_str().to_owned(), entry.access);
                if !seen_native.insert(key) {
                    return None;
                }
                if let Some(normalized) = canonicalize_preserving_symlinks(path.as_path())
                    .ok()
                    .and_then(|path| AbsolutePathBuf::from_absolute_path(path).ok())
                {
                    *path = normalized;
                }
            }
            Some(entry)
        })?;
    Ok(AdditionalPermissionProfile {
        network,
        file_system,
    })
}

fn normalize_file_system_permissions<PathType: Clone + Eq + Hash>(
    file_system: Option<FileSystemPermissions<PathType>>,
    mut normalize: impl FnMut(
        FileSystemSandboxEntry<PathType>,
    ) -> Option<FileSystemSandboxEntry<PathType>>,
) -> Result<Option<FileSystemPermissions<PathType>>, String> {
    let Some(file_system) = file_system else {
        return Ok(None);
    };
    let mut entries = Vec::with_capacity(file_system.entries.len());
    let mut seen = HashSet::new();
    for entry in file_system.entries {
        if matches!(&entry.path, FileSystemPath::GlobPattern { .. })
            && entry.access != FileSystemAccessMode::Deny
        {
            return Err("glob file system permissions only support deny-read entries".to_string());
        }
        if let Some(entry) = normalize(entry)
            && seen.insert(entry.clone())
        {
            entries.push(entry);
        }
    }
    Ok((!entries.is_empty()).then_some(FileSystemPermissions {
        entries,
        glob_scan_max_depth: file_system.glob_scan_max_depth,
    }))
}

pub fn merge_permission_profiles(
    base: Option<&AdditionalPermissionProfile>,
    permissions: Option<&AdditionalPermissionProfile>,
) -> Option<AdditionalPermissionProfile> {
    let Some(permissions) = permissions else {
        return base.cloned();
    };

    match base {
        Some(base) => Some(AdditionalPermissionProfile {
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

fn grants_network_access(permissions: Option<&NetworkPermissions>) -> bool {
    permissions.is_some_and(|network| network.enabled == Some(true))
}

fn merge_network_permissions(
    base: Option<&NetworkPermissions>,
    permissions: Option<&NetworkPermissions>,
) -> Option<NetworkPermissions> {
    (grants_network_access(base) || grants_network_access(permissions)).then_some(
        NetworkPermissions {
            enabled: Some(true),
        },
    )
}

fn intersect_network_permissions(
    requested: Option<&NetworkPermissions>,
    granted: Option<&NetworkPermissions>,
) -> Option<NetworkPermissions> {
    (grants_network_access(requested) && grants_network_access(granted)).then_some(
        NetworkPermissions {
            enabled: Some(true),
        },
    )
}

fn merge_file_system_permissions<PathType: Clone + Eq + Hash>(
    base: Option<&FileSystemPermissions<PathType>>,
    permissions: Option<&FileSystemPermissions<PathType>>,
) -> Option<FileSystemPermissions<PathType>> {
    match (base, permissions) {
        (Some(base), Some(permissions)) => Some(FileSystemPermissions {
            entries: merge_permission_entries(&base.entries, &permissions.entries),
            glob_scan_max_depth: merged_permission_depth(base, permissions),
        })
        .filter(|file_system| !file_system.is_empty()),
        (Some(base), None) => Some(base.clone()),
        (None, Some(permissions)) => Some(permissions.clone()),
        (None, None) => None,
    }
}

pub fn intersect_permission_profiles(
    requested: AdditionalPermissionProfile,
    granted: AdditionalPermissionProfile,
    cwd: &Path,
) -> AdditionalPermissionProfile {
    let file_system = requested
        .file_system
        .zip(granted.file_system.filter(|grant| !grant.entries.is_empty()))
        .and_then(|(requested_file_system, granted_file_system)| {
            let requested_policy =
                FileSystemSandboxPolicy::restricted(requested_file_system.entries.clone());
            let requested_access = requested_policy.prepare_access_with_cwd(cwd);
            let requested_read_deny_matcher = ReadDenyMatcher::new(&requested_policy, cwd);
            let mut entries = Vec::new();
            let mut seen = HashSet::new();
            for entry in granted_file_system.entries.iter().filter(|entry| {
                granted_file_system_entry_within_request(
                    &requested_file_system,
                    &requested_access,
                    requested_read_deny_matcher.as_ref(),
                    entry,
                    cwd,
                )
            }) {
                let entry = materialize_cwd_dependent_entry(entry, cwd);
                if seen.insert(entry.clone()) {
                    entries.push(entry);
                }
            }
            let write_paths = entries
                .iter()
                .filter(|entry| entry.access == FileSystemAccessMode::Write)
                .filter_map(|entry| resolve_permission_path(&entry.path, cwd))
                .map(|path| {
                    let canonical = canonical_permission_path(path.as_path());
                    (path, canonical)
                })
                .collect::<Vec<_>>();
            let read_narrows_write = |path: &FileSystemPath| {
                let Some(read_path) = resolve_permission_path(path, cwd) else {
                    return false;
                };
                let canonical_read = canonical_permission_path(read_path.as_path());
                write_paths.iter().any(|(write_path, canonical_write)| {
                    let lexical =
                        &read_path != write_path && read_path.starts_with(write_path.as_path());
                    let canonical = canonical_read
                        .as_ref()
                        .zip(canonical_write.as_ref())
                        .is_some_and(|(read, write)| read != write && read.starts_with(write));
                    lexical || canonical
                })
            };
            finish_file_system_grant(
                &requested_file_system,
                &granted_file_system,
                entries,
                seen,
                read_narrows_write,
                |entry| Some(materialize_cwd_dependent_entry(entry, cwd)),
            )
        });
    let network =
        intersect_network_permissions(requested.network.as_ref(), granted.network.as_ref());

    AdditionalPermissionProfile {
        network,
        file_system,
    }
}

fn merged_permission_depth<PathType>(
    left: &FileSystemPermissions<PathType>,
    right: &FileSystemPermissions<PathType>,
) -> Option<NonZeroUsize> {
    merge_glob_scan_max_depth(
        &left.entries,
        left.glob_scan_max_depth.map(usize::from),
        &right.entries,
        right.glob_scan_max_depth.map(usize::from),
    )
    .and_then(NonZeroUsize::new)
}

fn merge_glob_scan_max_depth<PathType>(
    left_entries: &[FileSystemSandboxEntry<PathType>],
    left_depth: Option<usize>,
    right_entries: &[FileSystemSandboxEntry<PathType>],
    right_depth: Option<usize>,
) -> Option<usize> {
    let left_depth = effective_glob_scan_depth(left_entries, left_depth);
    let right_depth = effective_glob_scan_depth(right_entries, right_depth);

    match (left_depth, right_depth) {
        (Some(GlobScanDepth::Unbounded), _) | (_, Some(GlobScanDepth::Unbounded)) => None,
        (Some(GlobScanDepth::Bounded(left)), Some(GlobScanDepth::Bounded(right))) => {
            Some(left.max(right))
        }
        (Some(GlobScanDepth::Bounded(depth)), None)
        | (None, Some(GlobScanDepth::Bounded(depth))) => Some(depth),
        (None, None) => None,
    }
}

fn effective_glob_scan_depth<PathType>(
    entries: &[FileSystemSandboxEntry<PathType>],
    depth: Option<usize>,
) -> Option<GlobScanDepth> {
    entries
        .iter()
        .any(|entry| {
            entry.access == FileSystemAccessMode::Deny
                && matches!(&entry.path, FileSystemPath::GlobPattern { .. })
        })
        .then_some(match depth {
            Some(depth) => GlobScanDepth::Bounded(depth),
            None => GlobScanDepth::Unbounded,
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobScanDepth {
    Bounded(usize),
    Unbounded,
}

fn granted_file_system_entry_within_request(
    requested: &FileSystemPermissions,
    requested_access: &PreparedFileSystemAccess<'_>,
    requested_read_deny_matcher: Option<&ReadDenyMatcher>,
    granted_entry: &FileSystemSandboxEntry,
    cwd: &Path,
) -> bool {
    if !granted_entry.access.can_read() {
        return false;
    }

    if let Some(path) = resolve_permission_path(&granted_entry.path, cwd) {
        if requested_read_deny_matcher.is_some_and(|matcher| matcher.is_read_denied(path.as_path()))
        {
            return false;
        }
        // The read-deny matcher already applies globs and defensive deny-root checks.
        return access_covers(
            requested_access.resolve_path_rules(path.as_path()),
            granted_entry.access,
        );
    }

    requested.entries.iter().any(|requested_entry| {
        access_covers(requested_entry.access, granted_entry.access)
            && requested_entry.path == granted_entry.path
    })
}

// The backend admits grants and resolves paths. Both backends then retain
// read-only descendants of accepted writes, followed by every deny from either
// side: lexical non-overlap cannot establish safety under aliases or globs.
fn finish_file_system_grant<PathType: Clone + Eq + Hash>(
    requested: &FileSystemPermissions<PathType>,
    granted: &FileSystemPermissions<PathType>,
    mut entries: Vec<FileSystemSandboxEntry<PathType>>,
    mut seen: HashSet<FileSystemSandboxEntry<PathType>>,
    read_narrows_write: impl Fn(&FileSystemPath<PathType>) -> bool,
    materialize: impl Fn(&FileSystemSandboxEntry<PathType>) -> Option<FileSystemSandboxEntry<PathType>>,
) -> Option<FileSystemPermissions<PathType>> {
    if entries.is_empty() {
        return None;
    }
    let sources = || requested.entries.iter().chain(&granted.entries);
    let reads = sources().filter(|entry| {
        entry.access == FileSystemAccessMode::Read && read_narrows_write(&entry.path)
    });
    let denies = sources().filter(|entry| entry.access == FileSystemAccessMode::Deny);
    for entry in reads.chain(denies) {
        // Never return a partial grant if a target constraint cannot be resolved.
        let entry = materialize(entry)?;
        if seen.insert(entry.clone()) {
            entries.push(entry);
        }
    }
    Some(FileSystemPermissions {
        entries,
        glob_scan_max_depth: merged_permission_depth(requested, granted),
    })
}

/// Resolve existing aliases along the path without requiring the final leaf
/// to exist. Restrictive read rules often name a not-yet-created descendant.
fn canonical_permission_path(path: &Path) -> Option<PathBuf> {
    for ancestor in path.ancestors() {
        match std::fs::canonicalize(ancestor) {
            Ok(canonical) => {
                return Some(canonical.join(path.strip_prefix(ancestor).ok()?));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

fn access_covers(requested: FileSystemAccessMode, granted: FileSystemAccessMode) -> bool {
    match granted {
        FileSystemAccessMode::Read => requested.can_read(),
        FileSystemAccessMode::Write => requested.can_write(),
        FileSystemAccessMode::Deny => false,
    }
}

fn materialize_cwd_dependent_entry(
    entry: &FileSystemSandboxEntry,
    cwd: &Path,
) -> FileSystemSandboxEntry {
    match &entry.path {
        FileSystemPath::Special {
            value: FileSystemSpecialPath::ProjectRoots { .. },
        } => resolve_permission_path(&entry.path, cwd)
            .map(|path| FileSystemSandboxEntry {
                path: FileSystemPath::Path { path },
                access: entry.access,
            })
            .unwrap_or_else(|| entry.clone()),
        FileSystemPath::GlobPattern { pattern } => FileSystemSandboxEntry {
            path: FileSystemPath::GlobPattern {
                pattern: AbsolutePathBuf::resolve_path_against_base(
                    pattern,
                    escape_glob_literal_path(&cwd.to_string_lossy()),
                )
                    .to_string_lossy()
                    .into_owned(),
            },
            access: entry.access,
        },
        FileSystemPath::Path { .. } | FileSystemPath::Special { .. } => entry.clone(),
    }
}

fn resolve_permission_path(path: &FileSystemPath, cwd: &Path) -> Option<AbsolutePathBuf> {
    match path {
        FileSystemPath::Path { path } => Some(path.clone()),
        FileSystemPath::GlobPattern { .. } => None,
        FileSystemPath::Special { value } => match value {
            FileSystemSpecialPath::Root => {
                let root = cwd.ancestors().last()?;
                AbsolutePathBuf::from_absolute_path(root).ok()
            }
            FileSystemSpecialPath::ProjectRoots { subpath } => {
                let cwd = AbsolutePathBuf::from_absolute_path(cwd).ok()?;
                Some(match subpath {
                    Some(subpath) => {
                        AbsolutePathBuf::resolve_path_against_base(subpath, cwd.as_path())
                    }
                    None => cwd,
                })
            }
            FileSystemSpecialPath::Tmpdir => {
                let tmpdir = std::env::var_os("TMPDIR")?;
                if tmpdir.is_empty() {
                    None
                } else {
                    AbsolutePathBuf::from_absolute_path(PathBuf::from(tmpdir)).ok()
                }
            }
            FileSystemSpecialPath::Minimal | FileSystemSpecialPath::Unknown { .. } => None,
        },
    }
}

fn merge_permission_entries<PathType: Clone + Eq + Hash>(
    base: &[FileSystemSandboxEntry<PathType>],
    permissions: &[FileSystemSandboxEntry<PathType>],
) -> Vec<FileSystemSandboxEntry<PathType>> {
    let mut merged = Vec::with_capacity(base.len() + permissions.len());
    let mut seen = HashSet::new();
    for entry in base.iter().chain(permissions.iter()) {
        if seen.insert(entry) {
            merged.push(entry.clone());
        }
    }
    merged
}

fn merge_file_system_policy_with_additional_permissions(
    file_system_policy: &FileSystemSandboxPolicy,
    additional_permissions: &FileSystemPermissions,
) -> FileSystemSandboxPolicy {
    match file_system_policy.kind {
        FileSystemSandboxKind::Restricted => {
            let mut merged_policy = file_system_policy.clone();
            let mut seen: HashSet<_> = file_system_policy.entries.iter().collect();
            for entry in &additional_permissions.entries {
                if seen.insert(entry) {
                    merged_policy.entries.push(entry.clone());
                }
            }
            merged_policy.glob_scan_max_depth = merge_glob_scan_max_depth(
                &file_system_policy.entries,
                file_system_policy.glob_scan_max_depth,
                &additional_permissions.entries,
                additional_permissions.glob_scan_max_depth.map(usize::from),
            );
            merged_policy
        }
        FileSystemSandboxKind::Unrestricted | FileSystemSandboxKind::ExternalSandbox => {
            file_system_policy.clone()
        }
    }
}

pub fn effective_file_system_sandbox_policy(
    file_system_policy: &FileSystemSandboxPolicy,
    additional_permissions: Option<&AdditionalPermissionProfile>,
) -> FileSystemSandboxPolicy {
    let Some(additional_permissions) = additional_permissions else {
        return file_system_policy.clone();
    };

    let Some(file_system_permissions) = additional_permissions.file_system.as_ref() else {
        return file_system_policy.clone();
    };
    if file_system_permissions.is_empty() {
        file_system_policy.clone()
    } else {
        merge_file_system_policy_with_additional_permissions(
            file_system_policy,
            file_system_permissions,
        )
    }
}

pub fn effective_network_sandbox_policy(
    network_policy: NetworkSandboxPolicy,
    additional_permissions: Option<&AdditionalPermissionProfile>,
) -> NetworkSandboxPolicy {
    if grants_network_access(additional_permissions.and_then(|profile| profile.network.as_ref())) {
        NetworkSandboxPolicy::Enabled
    } else {
        network_policy
    }
}

pub fn effective_permission_profile(
    permission_profile: &PermissionProfile,
    additional_permissions: Option<&AdditionalPermissionProfile>,
) -> PermissionProfile {
    let Some(additional_permissions) = additional_permissions else {
        return permission_profile.clone();
    };
    let additional_permissions = Some(additional_permissions);
    let (file_system_policy, network_policy) = permission_profile.to_runtime_permissions();
    let effective_file_system_policy =
        effective_file_system_sandbox_policy(&file_system_policy, additional_permissions);
    let effective_network_policy =
        effective_network_sandbox_policy(network_policy, additional_permissions);
    PermissionProfile::from_runtime_permissions_with_enforcement(
        permission_profile.enforcement(),
        &effective_file_system_policy,
        effective_network_policy,
    )
}

pub fn should_require_platform_sandbox(
    file_system_policy: &FileSystemSandboxPolicy,
    network_policy: NetworkSandboxPolicy,
    has_managed_network_requirements: bool,
) -> bool {
    if has_managed_network_requirements {
        return true;
    }

    if !network_policy.is_enabled() {
        return !matches!(
            file_system_policy.kind,
            FileSystemSandboxKind::ExternalSandbox
        );
    }

    match file_system_policy.kind {
        FileSystemSandboxKind::Restricted => !file_system_policy.has_full_disk_write_access(),
        FileSystemSandboxKind::Unrestricted | FileSystemSandboxKind::ExternalSandbox => false,
    }
}

