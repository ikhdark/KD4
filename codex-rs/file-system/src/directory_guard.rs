//! Pinning a directory chain without following links, and listing or validating what is pinned.

mod native_open;
mod patch_parents;

use std::ffi::OsStr;
use std::ffi::c_void;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::NTSTATUS;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows_sys::Win32::Storage::FileSystem::FILE_TRAVERSE;
pub use patch_parents::CreatedPatchParents;
pub use patch_parents::create_patch_parent_directories;
pub use patch_parents::is_patch_parent_recovery_required;
pub(crate) use native_open::create_pinned_new;
pub(crate) use native_open::open_pinned_existing;
use native_open::IoStatusBlock;
use native_open::ObjectAttributes;

/// Pin every directory in a native absolute spelling against rename/removal.
/// Open each child relative to its pinned parent without following a reparse
/// point. A later absolute pathname operation must not rely on the pins alone:
/// delete sharing does not prevent an in-place change to reparse attributes.
/// Sharing violations fail immediately; this never waits on another writer.
pub fn lock_directory_chain(path: &Path) -> io::Result<Vec<File>> {
    let path = normalize_guarded_path(path)?;
    lock_normalized_directory_chain(&path)
}

pub(crate) fn normalize_guarded_path(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory guard requires an absolute path",
        ));
    }
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "parent traversal is not allowed in a guarded path",
        ));
    }
    // Win32 spelling normalization is lexical; it doesn't resolve links.
    // Verbatim paths (including lossless native names) remain unchanged.
    let normalized = std::path::absolute(path)?;
    if normalized.components().next() != path.components().next() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded path normalization changes the path namespace",
        ));
    }
    Ok(normalized)
}

pub(crate) fn lock_normalized_directory_chain(path: &Path) -> io::Result<Vec<File>> {
    let mut current = PathBuf::new();
    let mut handles = Vec::new();
    for component in path.components() {
        let file = match component {
            Component::Prefix(_) => {
                current.push(component);
                continue;
            }
            Component::CurDir => continue,
            Component::RootDir => {
                current.push(component);
                pin_directory_by_path(&current)?
            }
            Component::Normal(name) => {
                current.push(component);
                let parent = handles.last().ok_or_else(missing_guarded_root)?;
                pin_child_directory(parent, name, &current)?
            }
            Component::ParentDir => return Err(guarded_parent_traversal()),
        };
        handles.push(file);
    }
    Ok(handles)
}

pub(crate) fn missing_guarded_root() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "guarded path requires a pinned root",
    )
}

/// Re-check directories already pinned by [`lock_directory_chain`] through
/// their retained handles: each must still be a directory, not a reparse point.
/// The retained handles deny rename and delete, but this check is not atomic
/// with a later absolute pathname lookup.
pub fn validate_pinned_directories(handles: &[File]) -> io::Result<()> {
    handles.iter().try_for_each(check_pinned_directory)
}

/// Pin descendants relative to a retained base directory without reopening
/// the base's pathname. The caller retains the base chain for the operation.
pub fn lock_directory_components_below(
    base: &Path,
    pinned_base: &File,
    path: &Path,
) -> io::Result<Vec<File>> {
    let rest = path.strip_prefix(base).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded path is outside its pinned base",
        )
    })?;
    let mut current = base.to_path_buf();
    let mut handles = Vec::new();
    for component in rest.components() {
        let name = match component {
            Component::Normal(name) => name,
            Component::CurDir => continue,
            _ => return Err(guarded_parent_traversal()),
        };
        current.push(name);
        let parent = handles.last().unwrap_or(pinned_base);
        handles.push(pin_child_directory(parent, name, &current)?);
    }
    Ok(handles)
}

fn guarded_parent_traversal() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "parent traversal is not allowed in a guarded path",
    )
}

fn open_child_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    open_pinned_existing(
        parent,
        name,
        FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        true,
    )
}

fn pin_child_directory(parent: &File, name: &OsStr, current: &Path) -> io::Result<File> {
    let handle = open_child_directory(parent, name)
        .map_err(|error| directory_pin_error(current, error))?;
    check_pinned_directory(&handle)?;
    Ok(handle)
}

/// A pinned directory namespace for a bounded group of reads. Resolve each
/// child against the retained handle, never by reopening an absolute path.
pub struct PinnedDirectory {
    path: PathBuf,
    chain: Vec<File>,
    _capture: File,
}

impl PinnedDirectory {
    pub fn open(path: &Path) -> io::Result<Self> {
        let path = normalize_guarded_path(path)?;
        let chain = lock_normalized_directory_chain(&path)?;
        let leaf = chain.last().ok_or_else(missing_guarded_root)?;
        let capture = Self::capture(leaf)?;
        Ok(Self { path, chain, _capture: capture })
    }

    fn capture(directory: &File) -> io::Result<File> {
        crate::patch_capture::guard_read_for_resolved_parent(&crate::resolved_file_path(directory)?)
    }

    fn leaf(&self) -> io::Result<&File> {
        self.chain.last().ok_or_else(missing_guarded_root)
    }

    pub fn validate(&self) -> io::Result<()> {
        validate_pinned_directories(&self.chain)
    }

    pub fn case_sensitive(&self) -> io::Result<Option<bool>> {
        crate::confined_file::directory_case_sensitive_by_handle(self.leaf()?)
    }

    pub fn open_listing(&self) -> io::Result<File> {
        let parent = self.chain.iter().rev().nth(1);
        let listing = open_pinned_directory_for_listing(&self.path, parent)?;
        if parent.is_none() && crate::file_identity(self.leaf()?)? != crate::file_identity(&listing)? {
            return Err(io::Error::other("directory root changed before enumeration"));
        }
        Ok(listing)
    }

    pub fn open_file(&self, name: &OsStr) -> io::Result<(File, std::fs::Metadata)> {
        crate::confined_file::open_pinned_regular_file(self.leaf()?, name, &self.path.join(name))
    }

    /// Inspect a descendant without following its final component. Missing
    /// children are distinct from an unavailable or changed pinned root.
    pub fn metadata(&self, relative: &Path) -> io::Result<std::fs::Metadata> {
        if relative.components().any(|part| !matches!(part, Component::Normal(_))) {
            return Err(guarded_parent_traversal());
        }
        let name = relative.file_name().ok_or_else(missing_guarded_root)?;
        let parent = relative.parent().ok_or_else(missing_guarded_root)?;
        let below = lock_directory_components_below(
            &self.path, self.leaf()?, &self.path.join(parent),
        )?;
        let directory = below.last().unwrap_or(self.leaf()?);
        let _capture = if below.is_empty() {
            None
        } else {
            Some(Self::capture(directory).map_err(io::Error::other)?)
        };
        let result = open_pinned_existing(
            directory, name, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, true,
        ).and_then(|file| file.metadata());
        validate_pinned_directories(&below)?;
        self.validate()?;
        result
    }
}

/// Enumerate a fresh handle opened for listing. The caller owns its pins,
/// cancellation policy and entry limit; returning false ends the walk.
pub fn visit_directory_entries(
    directory: &File,
    check_cancelled: impl Fn() -> io::Result<()>,
    mut visit: impl FnMut(
        std::ffi::OsString,
        &windows_sys::Win32::Storage::FileSystem::FILE_FULL_DIR_INFO,
    ) -> io::Result<bool>,
) -> io::Result<()> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
    use windows_sys::Win32::Storage::FileSystem as win32;

    const NAME_OFFSET: usize = std::mem::offset_of!(win32::FILE_FULL_DIR_INFO, FileName);
    let invalid_record =
        || io::Error::new(io::ErrorKind::InvalidData, "invalid directory enumeration record");
    // FILE_FULL_DIR_INFO records require 8-byte alignment and hold native UTF-16.
    let mut buffer = [0u64; 2048];
    let mut kind = win32::FileFullDirectoryRestartInfo;
    loop {
        check_cancelled()?;
        // SAFETY: the buffer is aligned, initialized and writable for its
        // entire length; the synchronous call does not retain its pointer.
        let ok = unsafe {
            win32::GetFileInformationByHandleEx(
                directory.as_raw_handle(),
                kind,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&buffer) as u32,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            // An empty volume root can report FILE_NOT_FOUND on its first query.
            if error.raw_os_error().is_some_and(|code| {
                matches!(code as u32, ERROR_FILE_NOT_FOUND | ERROR_NO_MORE_FILES)
            }) {
                return Ok(());
            }
            return Err(error);
        }
        kind = win32::FileFullDirectoryInfo;
        // SAFETY: u8 can read the initialized buffer's entire byte representation.
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), std::mem::size_of_val(&buffer))
        };
        let mut offset = 0;
        loop {
            check_cancelled()?;
            let remaining = bytes
                .get(offset..)
                .filter(|bytes| bytes.len() >= std::mem::size_of::<win32::FILE_FULL_DIR_INFO>())
                .ok_or_else(invalid_record)?;
            // SAFETY: enough initialized bytes are present for the integer-only
            // structure, including its one-unit trailing member.
            let info = unsafe {
                remaining
                    .as_ptr()
                    .cast::<win32::FILE_FULL_DIR_INFO>()
                    .read_unaligned()
            };
            let next = info.NextEntryOffset as usize;
            let end = if next == 0 { remaining.len() } else { next };
            let name_bytes = info.FileNameLength as usize;
            if !next.is_multiple_of(8)
                || end > remaining.len()
                || name_bytes == 0
                || !name_bytes.is_multiple_of(2)
                || name_bytes > end.saturating_sub(NAME_OFFSET)
            {
                return Err(invalid_record());
            }
            // SAFETY: bounds are checked above, and both the record and the
            // UTF-16 member offset are aligned for u16.
            let name = unsafe {
                std::slice::from_raw_parts(
                    remaining.as_ptr().add(NAME_OFFSET).cast::<u16>(),
                    name_bytes / 2,
                )
            };
            // Skip Win32's virtual current and parent entries as std::fs does.
            if !matches!(name, [46] | [46, 46])
                && !visit(std::ffi::OsString::from_wide(name), &info)?
            {
                return Ok(());
            }
            if next == 0 {
                break;
            }
            offset += next;
        }
    }
}

/// Open an independent enumeration cursor for a directory whose chain is
/// still pinned. For a non-root, open only its native basename relative to
/// the pinned parent. Without a parent, only an absolute filesystem root
/// may be opened; the caller must check its identity against the root pin.
pub fn open_pinned_directory_for_listing(path: &Path, parent: Option<&File>) -> io::Result<File> {
    let access = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES;
    if let Some(parent) = parent {
        let name = path.file_name().ok_or_else(missing_guarded_root)?;
        let handle = open_pinned_existing(
            parent,
            name,
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            true,
        )?;
        check_pinned_directory(&handle)?;
        Ok(handle)
    } else if path.is_absolute() && path.parent().is_none() {
        pin_directory_by_path_with_access(path, access)
    } else {
        Err(missing_guarded_root())
    }
}

fn pin_directory_by_path(current: &Path) -> io::Result<File> {
    // Attribute-only handles do not participate in Windows sharing checks.
    // Traverse access pins without requiring permission to list ancestors.
    pin_directory_by_path_with_access(current, FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
}

fn pin_directory_by_path_with_access(current: &Path, access: u32) -> io::Result<File> {
    let handle = OpenOptions::new()
        .read(true)
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(current)
        .map_err(|error| directory_pin_error(current, error))?;
    check_pinned_directory(&handle)?;
    Ok(handle)
}

/// A pinned handle or native open established a type/redirect conflict.
/// An arbitrary access denial is not evidence of a stale binding.
#[derive(Debug)]
struct GuardedPathMismatch(String);

impl std::fmt::Display for GuardedPathMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GuardedPathMismatch {}

pub(crate) fn path_mismatch(kind: io::ErrorKind, message: impl Into<String>) -> io::Error {
    io::Error::new(kind, GuardedPathMismatch(message.into()))
}

pub fn is_guarded_path_mismatch(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|cause| cause.is::<GuardedPathMismatch>())
}

fn directory_pin_error(path: &Path, error: io::Error) -> io::Error {
    let message = format!("cannot pin directory {} without following links: {error}", path.display());
    if is_guarded_path_mismatch(&error) {
        path_mismatch(error.kind(), message)
    } else {
        io::Error::new(error.kind(), message)
    }
}

// A missing admission lock or a failed query on an already opened handle
// says nothing about whether the requested directory entry exists.
pub(crate) fn non_lookup_error(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => io::Error::other(error),
        _ => error,
    }
}

fn check_pinned_directory(handle: &File) -> io::Result<()> {
    let metadata = handle.metadata().map_err(non_lookup_error)?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(path_mismatch(
            io::ErrorKind::PermissionDenied,
            "guarded directory traversal refuses a reparse point or non-directory",
        ));
    }
    Ok(())
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtCreateFile(
        file_handle: *mut HANDLE,
        desired_access: u32,
        object_attributes: *const ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *const c_void,
        ea_length: u32,
    ) -> NTSTATUS;
}
