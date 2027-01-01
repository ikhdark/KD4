//! Owns creating a patch's missing parent directories so that they can be rolled back.

use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use windows_sys::Win32::Storage::FileSystem::DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;

use super::check_pinned_directory;
use super::directory_pin_error;
use super::lock_normalized_directory_chain;
use super::missing_guarded_root;
use super::native_open::create_pinned_directory;
use super::native_open::open_pinned_existing;
use super::normalize_guarded_path;
use super::open_child_directory;
use super::pin_directory_by_path;

/// Open creation handles stay live until settlement: a reused numeric ID
/// after removal cannot be confused with one of this patch's objects.
pub struct CreatedPatchParents(Vec<(PathBuf, File)>);

impl CreatedPatchParents {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Remove children before parents. A concurrently populated directory
    /// remains intact; no attribute check is used as a substitute for rmdir.
    pub fn rollback(self) -> io::Result<()> {
        let mut failures = Vec::new();
        for (path, created) in self.0.into_iter().rev() {
            if let Err(error) = remove_created_empty_directory(&path, &created) {
                failures.push(format!("{}: {error}", path.display()));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(failures.join("; ")))
        }
    }
}

#[derive(Debug)]
struct PatchParentRecoveryRequired {
    creation: io::Error,
    rollback: io::Error,
}

impl std::fmt::Display for PatchParentRecoveryRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; parent directory rollback incomplete: {}", self.creation, self.rollback)
    }
}

impl std::error::Error for PatchParentRecoveryRequired {}

/// Failed creation left directory effects before the caller could receive a lease.
pub fn is_patch_parent_recovery_required(error: &io::Error) -> bool {
    error.get_ref().is_some_and(<dyn std::error::Error + Send + Sync>::is::<PatchParentRecoveryRequired>)
}

/// Ensure the directory tree exists, recording only FILE_CREATE outcomes.
/// Walk from an owned root instead of reopening mutable parent spellings.
pub fn create_patch_parent_directories(path: &Path) -> io::Result<CreatedPatchParents> {
    let path = normalize_guarded_path(path)?;
    let mut created = CreatedPatchParents(Vec::new());
    if let Err(error) = ensure_patch_parents(&path, &mut created) {
        // Creation may have failed after some parents had already been made.
        return match created.rollback() {
            Ok(()) => Err(error),
            Err(rollback) => Err(io::Error::new(
                error.kind(),
                PatchParentRecoveryRequired { creation: error, rollback },
            )),
        };
    }
    Ok(created)
}

fn ensure_patch_parents(path: &Path, created: &mut CreatedPatchParents) -> io::Result<()> {
    let mut current = PathBuf::new();
    let mut chain = Vec::new();
    for component in path.components() {
        current.push(component);
        match component {
            Component::Prefix(_) | Component::CurDir => {}
            Component::RootDir => chain.push(pin_directory_by_path(&current)?),
            Component::Normal(name) => {
                let parent = chain.last().ok_or_else(missing_guarded_root)?;
                let open = || open_child_directory(parent, name);
                let pinned = match open() {
                    Ok(pinned) => pinned,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        match create_pinned_directory(parent, name) {
                            Ok(handle) => {
                                let index = created.0.len();
                                created.0.push((current.clone(), handle));
                                let pinned = open()?;
                                let original = &created.0[index].1;
                                if crate::file_identity(original)? != crate::file_identity(&pinned)? {
                                    return Err(io::Error::other("created patch parent was replaced"));
                                }
                                pinned
                            }
                            // Another writer already made this directory. It
                            // must not be enrolled in this patch's rollback.
                            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => open()?,
                            Err(error) => return Err(directory_pin_error(&current, error)),
                        }
                    }
                    Err(error) => return Err(directory_pin_error(&current, error)),
                };
                check_pinned_directory(&pinned)?;
                chain.push(pinned);
            }
            Component::ParentDir => return Err(missing_guarded_root()),
        }
    }
    Ok(())
}

fn remove_created_empty_directory(path: &Path, original: &File) -> io::Result<()> {
    let parent_path = path.parent().ok_or_else(missing_guarded_root)?;
    let name = path.file_name().ok_or_else(missing_guarded_root)?;
    let parents = match lock_normalized_directory_chain(parent_path) {
        Ok(parents) => parents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let parent = parents.last().ok_or_else(missing_guarded_root)?;
    let current = match open_pinned_existing(
        parent, name, FILE_READ_ATTRIBUTES | DELETE,
        FILE_SHARE_READ | FILE_SHARE_WRITE, true,
    ) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if crate::file_identity(original)? != crate::file_identity(&current)? {
        return Ok(());
    }
    check_pinned_directory(&current)?;
    // The open denies rename/delete and SetFileInformationByHandle acts on
    // the bound directory. Windows atomically refuses a nonempty directory.
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: current is live with DELETE access and info has the required layout.
    if unsafe {
        SetFileInformationByHandle(
            current.as_raw_handle(), FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0 {
        // A concurrent occupant must be preserved, but the parent we
        // created still exists. Do not certify complete rollback.
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
