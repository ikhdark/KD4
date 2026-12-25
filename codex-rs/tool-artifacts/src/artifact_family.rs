//! Artifact-family discovery, protection markers and physical removal. Owns which file names belong to a family.
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use crate::{
    ArtifactProtection,
    DURABLE_RECEIPT_PROTECTION_EXTENSION, ToolOutputArtifactId,
    logical_metadata_path, logical_transaction_path,
    retire_pending_artifact_sync,
};
use crate::retention::index::tool_output_root_for_directory;
use crate::retention::locks::retention_shared_lock_held;
#[cfg(windows)]
use crate::immutable_snapshot_cache;
pub(super) use crate::protection_marker::active_tool_history_protection_path;
pub(super) use crate::protection_marker::artifact_is_protected_blocking;
pub(super) use crate::protection_marker::open_protection_marker;
pub(super) use crate::protection_marker::protection_marker_matches;

pub(super) const FAMILY_BYTES_OVERFLOWED: &str = "logical artifact byte total overflowed";
pub(super) const LOG_SUFFIX: &str = ".log";
pub(super) const METADATA_SUFFIX: &str = ".meta.json";
pub(super) const SEGMENT_INFIX: &str = ".segment-";
pub(super) const STATUS_SUFFIX: &str = ".status";

/// What one file is to the artifact family whose stem is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FamilyMember {
    Log,
    Metadata,
    /// Any segment suffix, including a stray one that is no index.
    Segment,
    Protection,
    /// Diagnostic only; survives the eviction of its family.
    Status,
}

impl FamilyMember {
    pub(super) fn of(stem: &str, name: &str) -> Option<Self> {
        match name.strip_prefix(stem)? {
            LOG_SUFFIX => Some(Self::Log),
            METADATA_SUFFIX => Some(Self::Metadata),
            STATUS_SUFFIX => Some(Self::Status),
            suffix if suffix.starts_with(SEGMENT_INFIX) => Some(Self::Segment),
            suffix => ArtifactProtection::from_extension(suffix.strip_prefix('.'))
                .map(|_| Self::Protection),
        }
    }

    /// Whether retention quotas charge the file.
    fn is_charged(self) -> bool {
        matches!(self, Self::Log | Self::Metadata | Self::Segment)
    }
}

pub(super) fn logical_artifact_stem(name: &str) -> Option<&str> {
    if let Some(stem) = name.strip_suffix(LOG_SUFFIX) {
        return Some(stem);
    }
    if let Some(stem) = name.strip_suffix(METADATA_SUFFIX) {
        return Some(stem);
    }
    let (stem, segment) = name.rsplit_once(SEGMENT_INFIX)?;
    (!stem.is_empty() && !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(stem)
}

pub(super) fn logical_artifact_family_exists(path: &Path) -> std::io::Result<bool> {
    let Some(directory) = path.parent() else {
        return Ok(false);
    };
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    #[cfg(windows)]
    {
        let mut occupied = false;
        match visit_windows_artifact_family(directory, stem, |_, _| { occupied = true; Ok(()) }) {
            Ok(true) => return Ok(occupied),
            Ok(false) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    let prefix = format!("{stem}.");
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let name = entry?.file_name();
        if name.to_string_lossy().starts_with(&prefix) {
            return Ok(true);
        }
    }
    Ok(false)
}

type EvictionFamilyMembers = Vec<(PathBuf, bool)>;

/// Reuse one bounded listing within a hold of the cooperative retention lock.
/// A later pass creates a new inventory. Incomplete or oversized observations
/// fall back to the exact single-family scan, never to an empty family.
#[derive(Default)]
pub(super) struct EvictionFamilyInventory {
    directories: BTreeMap<PathBuf, Option<BTreeMap<String, EvictionFamilyMembers>>>,
}

impl EvictionFamilyInventory {
    pub(super) fn take(&mut self, path: &Path) -> std::io::Result<EvictionFamilyMembers> {
        let Some(directory) = path.parent() else { return logical_artifact_family_members(path); };
        let Some(stem) = path.file_stem().and_then(|part| part.to_str()) else {
            return logical_artifact_family_members(path);
        };
        if ToolOutputArtifactId::parse_canonical(stem).is_none()
            || !retention_shared_lock_held(&tool_output_root_for_directory(directory))
        {
            return logical_artifact_family_members(path);
        }
        if !self.directories.contains_key(directory) && self.directories.len() < 4 {
            self.directories.insert(directory.to_path_buf(), Self::scan(directory)?);
        }
        let Some(Some(families)) = self.directories.get_mut(directory) else {
            return logical_artifact_family_members(path);
        };
        let mut members = families.remove(stem).unwrap_or_default();
        // Ordinary files and fixed sidecars need no directory listing and are
        // observed immediately under the selected family's writer lock.
        for (member, remove) in [
            (path.to_path_buf(), true),
            (logical_metadata_path(path), true),
            (active_tool_history_protection_path(path), true),
            (path.with_extension(DURABLE_RECEIPT_PROTECTION_EXTENSION), true),
            (path.with_extension("status"), false),
        ] {
            match std::fs::symlink_metadata(&member) {
                Ok(_) => members.push((member, remove)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(members)
    }

    fn scan(directory: &Path) -> std::io::Result<Option<BTreeMap<String, EvictionFamilyMembers>>> {
        let mut families = BTreeMap::<String, EvictionFamilyMembers>::new();
        let mut charge = 0_usize;
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { return Ok(None); };
            // Only extra segments require discovery. A large directory full
            // of small protected receipts should not fill the inventory.
            if let Some((stem, _)) = name.split_once(SEGMENT_INFIX) {
                let path = entry.path();
                charge = charge.saturating_add(256 + 2 * path.as_os_str().len() + stem.len());
                if charge > 1024 * 1024 {
                    return Ok(None);
                }
                families.entry(stem.to_owned()).or_default().push((path, true));
            }
        }
        Ok(Some(families))
    }
}

#[cfg(windows)]
fn visit_windows_artifact_family(
    directory: &Path,
    stem: &str,
    mut visit: impl FnMut(&std::ffi::OsStr, u64) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    use std::mem::MaybeUninit;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        WIN32_FIND_DATAW,
    };

    if ToolOutputArtifactId::parse_canonical(stem).is_none() {
        // Keep the exact legacy observation for noncanonical names; never
        // reinterpret their literal filesystem characters as wildcards.
        return Ok(false);
    }
    let prefix = format!("{stem}.");
    let pattern = std::fs::canonicalize(directory)?.join(format!("{prefix}*"));
    let encoded: Vec<u16> = pattern.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    if encoded[..encoded.len() - 1].contains(&0) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"));
    }

    struct SearchHandle(HANDLE);
    impl Drop for SearchHandle {
        fn drop(&mut self) {
            // SAFETY: only the successfully opened enumeration is stored here.
            unsafe { FindClose(self.0) };
        }
    }
    let mut data = MaybeUninit::<WIN32_FIND_DATAW>::uninit();
    // SAFETY: the absolute search pattern is NUL terminated, the optional
    // search filter is unused, and the aligned output buffer is large enough.
    let handle = unsafe {
        FindFirstFileExW(encoded.as_ptr(), FindExInfoBasic, data.as_mut_ptr().cast(),
            FindExSearchNameMatch, std::ptr::null(), 0)
    };
    if handle == INVALID_HANDLE_VALUE {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            return Ok(true); // Existing directory, no files for that family.
        }
        if error.kind() == std::io::ErrorKind::Unsupported {
            return Ok(false);
        }
        return Err(error);
    }
    let handle = SearchHandle(handle);
    loop {
        // SAFETY: successful Find{First,Next}FileW initialized the record.
        let item = unsafe { data.assume_init_ref() };
        let name = &item.cFileName[..item.cFileName.iter().position(|c| *c == 0)
            .unwrap_or(item.cFileName.len())];
        let name = std::ffi::OsString::from_wide(name);
        // Windows patterns can match case-folded names or aliases. Keep the
        // original exact family-name rule before the caller sizes or removes.
        if name.to_string_lossy().starts_with(&prefix) {
            let bytes = (u64::from(item.nFileSizeHigh) << 32) | u64::from(item.nFileSizeLow);
            visit(&name, bytes)?;
        }
        // SAFETY: the search handle is owned and data is an aligned output buffer.
        if unsafe { FindNextFileW(handle.0, data.as_mut_ptr()) } == 0 {
            let error = std::io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(true)
            } else {
                Err(error)
            };
        }
    }
}

/// One observed family for eviction accounting and removal. The status file
/// is diagnostic-only; transaction markers are retired last.
fn logical_artifact_family_members(path: &Path) -> std::io::Result<Vec<(PathBuf, bool)>> {
    let Some(directory) = path.parent() else { return Ok(Vec::new()); };
    let stem = path.file_stem().and_then(|value| value.to_str()).unwrap_or_default();
    let mut members = Vec::new();
    let mut observe = |name: &std::ffi::OsStr| {
        if let Some(member) = FamilyMember::of(stem, &name.to_string_lossy()) {
            members.push((directory.join(name), member != FamilyMember::Status));
        }
    };
    #[cfg(windows)]
    if visit_windows_artifact_family(directory, stem, |name, _| { observe(name); Ok(()) })? {
        return Ok(members);
    }
    for entry in std::fs::read_dir(directory)? {
        observe(&entry?.file_name());
    }
    Ok(members)
}

pub(super) fn remove_logical_artifact_files(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let _cache_mutation = immutable_snapshot_cache::shared().mutating(path);
    let members = logical_artifact_family_members(path)?;
    remove_listed_logical_artifact_files(path, &members)
}

pub(super) fn remove_listed_logical_artifact_files(
    path: &Path,
    members: &[(PathBuf, bool)],
) -> std::io::Result<()> {
    for (member, should_remove) in members {
        if !*should_remove {
            continue;
        }
        #[cfg(windows)]
        let _cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(member);
        match std::fs::remove_file(member) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        retire_pending_artifact_sync(member);
    }
    match std::fs::remove_file(logical_transaction_path(path)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

// One directory pass accounts for every segment and sidecar. Scan-only roots
// must not rescan the directory once per artifact (quadratic in family count).
pub(super) fn logical_artifact_sizes_in_directory(directory: &Path) -> std::io::Result<BTreeMap<String, u64>> {
    let mut sizes = BTreeMap::<String, u64>::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(logical_artifact_stem) else {
            continue;
        };
        let bytes = sizes.entry(stem.to_string()).or_default();
        *bytes = bytes.checked_add(entry.metadata()?.len()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                FAMILY_BYTES_OVERFLOWED,
            )
        })?;
    }
    Ok(sizes)
}

pub(super) fn logical_artifact_disk_bytes(path: &Path) -> std::io::Result<u64> {
    let Some(directory) = path.parent() else {
        return Ok(0);
    };
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let mut bytes = 0_u64;
    let counted = |name: &std::ffi::OsStr| {
        FamilyMember::of(stem, &name.to_string_lossy()).is_some_and(FamilyMember::is_charged)
    };
    let mut charge = |len| -> std::io::Result<()> {
        bytes = bytes.checked_add(len).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, FAMILY_BYTES_OVERFLOWED)
        })?;
        Ok(())
    };
    #[cfg(windows)]
    if visit_windows_artifact_family(directory, stem, |name, len| {
        if counted(name) { charge(len)?; }
        Ok(())
    })? {
        return Ok(bytes);
    }
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if counted(&entry.file_name()) {
            charge(entry.metadata()?.len())?;
        }
    }
    Ok(bytes)
}
