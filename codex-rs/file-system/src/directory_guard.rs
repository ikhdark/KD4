use std::ffi::OsStr;
use std::ffi::c_void;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::ptr;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::NTSTATUS;
use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;
use windows_sys::Win32::Foundation::OBJ_DONT_REPARSE;
use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
use windows_sys::Win32::Foundation::STATUS_FILE_IS_A_DIRECTORY;
use windows_sys::Win32::Foundation::STATUS_REPARSE_POINT_ENCOUNTERED;
use windows_sys::Win32::Foundation::UNICODE_STRING;
use windows_sys::Win32::Security::SECURITY_QUALITY_OF_SERVICE;
use windows_sys::Win32::Security::SecurityIdentification;
use windows_sys::Win32::Storage::FileSystem::DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows_sys::Win32::Storage::FileSystem::FILE_TRAVERSE;
use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;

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
    error.get_ref().is_some_and(|cause| cause.is::<PatchParentRecoveryRequired>())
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

// Match the WDK ABI without enabling its kernel-mode bindings for this crate.
#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: HANDLE,
    object_name: *const UNICODE_STRING,
    attributes: u32,
    security_descriptor: *const c_void,
    security_quality_of_service: *const SECURITY_QUALITY_OF_SERVICE,
}

#[repr(C)]
union IoStatus {
    status: NTSTATUS,
    pointer: *mut c_void,
}

#[repr(C)]
struct IoStatusBlock {
    status: IoStatus,
    information: usize,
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

const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const FILE_DIRECTORY_FILE: u32 = 1;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0020;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0040;
const FILE_OPEN_FOR_BACKUP_INTENT: u32 = 0x4000;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Open one existing object relative to an already-open directory. The
/// caller still checks the returned object's type and reparse attributes.
pub(crate) fn open_pinned_existing(
    parent: &File,
    name: &OsStr,
    desired_access: u32,
    share_mode: u32,
    backup_semantics: bool,
) -> io::Result<File> {
    let type_options = if backup_semantics {
        FILE_OPEN_FOR_BACKUP_INTENT
    } else {
        FILE_NON_DIRECTORY_FILE
    };
    open_pinned(parent, name, desired_access, share_mode,
        FILE_OPEN_REPARSE_POINT | type_options, FILE_OPEN)
}

/// Create one new regular file without reopening any pathname component.
pub(crate) fn create_pinned_new(
    parent: &File,
    name: &OsStr,
    desired_access: u32,
    share_mode: u32,
) -> io::Result<File> {
    open_pinned(parent, name, desired_access, share_mode,
        FILE_OPEN_REPARSE_POINT | FILE_NON_DIRECTORY_FILE, FILE_CREATE)
}

fn create_pinned_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    open_pinned(parent, name, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        FILE_DIRECTORY_FILE, FILE_CREATE)
}

fn open_pinned(
    parent: &File,
    name: &OsStr,
    desired_access: u32,
    share_mode: u32,
    options: u32,
    disposition: u32,
) -> io::Result<File> {
    let mut wide = name.encode_wide().collect::<Vec<_>>();
    let invalid_component = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded open requires one native child name",
        )
    };
    if wide.is_empty()
        || matches!(wide.as_slice(), [0x2e] | [0x2e, 0x2e])
        || wide.iter().any(|unit| matches!(*unit, 0 | 0x2f | 0x5c))
    {
        return Err(invalid_component());
    }
    let length = wide
        .len()
        .checked_mul(size_of::<u16>())
        .and_then(|bytes| u16::try_from(bytes).ok())
        .ok_or_else(invalid_component)?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: wide.as_mut_ptr(),
    };
    let qos = SECURITY_QUALITY_OF_SERVICE {
        Length: size_of::<SECURITY_QUALITY_OF_SERVICE>() as u32,
        ImpersonationLevel: SecurityIdentification,
        ContextTrackingMode: 0, // Static tracking, as in SECURITY_IDENTIFICATION.
        EffectiveOnly: 0,
    };
    let attributes = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: parent.as_raw_handle(),
        object_name: &name,
        // Start at the parent object rather than looking up its name again.
        // Refuse any reparse that the filesystem or a filter still reports.
        attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        security_descriptor: ptr::null(),
        security_quality_of_service: &qos,
    };
    let mut status_block = IoStatusBlock {
        status: IoStatus {
            pointer: ptr::null_mut(),
        },
        information: 0,
    };
    let mut handle = ptr::null_mut();
    // SAFETY: parent keeps the root handle alive, the counted UTF-16 name and
    // attributes live throughout the synchronous call, and both outputs are
    // valid writable storage.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access | SYNCHRONIZE,
            &attributes,
            &mut status_block,
            ptr::null(),
            0,
            share_mode,
            disposition,
            FILE_SYNCHRONOUS_IO_NONALERT | options,
            ptr::null(),
            0,
        )
    };
    if status == STATUS_REPARSE_POINT_ENCOUNTERED {
        return Err(path_mismatch(
            io::ErrorKind::PermissionDenied,
            "guarded open refuses a reparse point",
        ));
    }
    if status < 0 {
        // SAFETY: the conversion accepts any NTSTATUS value and uses no pointers.
        let error = io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) as i32 });
        return Err(if status == STATUS_FILE_IS_A_DIRECTORY {
            path_mismatch(error.kind(), error.to_string())
        } else {
            error
        });
    }
    // SAFETY: NtCreateFile succeeded and transferred ownership of this handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}
