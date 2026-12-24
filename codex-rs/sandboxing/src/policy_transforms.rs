use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::NetworkPermissions;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxKind;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::canonicalize_preserving_symlinks;
use std::collections::HashSet;
use std::hash::Hash;
use std::num::NonZeroUsize;

mod uri;

pub use uri::effective_permission_profile_uri;
pub use uri::intersect_uri_permission_profiles;
pub use uri::merge_uri_permission_profiles;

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

// Retain read-only descendants of accepted writes and every deny from either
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

fn access_covers(requested: FileSystemAccessMode, granted: FileSystemAccessMode) -> bool {
    match granted {
        FileSystemAccessMode::Read => requested.can_read(),
        FileSystemAccessMode::Write => requested.can_write(),
        FileSystemAccessMode::Deny => false,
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
